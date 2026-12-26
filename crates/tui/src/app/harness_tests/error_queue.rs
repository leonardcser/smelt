use super::*;
use protocol::TurnEvent;

/// Records the latest `turn_end` payload in the Lua global `turn_end`.
fn record_turn_end(app: &mut TestApp) {
    app.run_session_lua(r#"smelt.events.on("turn_end", function(ev) _G.turn_end = ev end)"#)
        .unwrap();
}

fn recorded_turn_end(app: &mut TestApp) -> mlua::Table {
    app.drain_signals_pending();
    app.session
        .lua
        .lua
        .globals()
        .get("turn_end")
        .expect("turn_end should be published")
}

#[test]
fn turn_error_ends_the_turn_and_preserves_both_queue_stages() {
    let mut app = TestApp::builder().build();
    record_turn_end(&mut app);
    app.start_turn(1);
    app.steer("steer during error");
    app.push_queued_message("next turn after error".to_string());

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "connection failed".to_string(),
            kind: None,
            retry_at_ms: None,
        },
    )));

    assert!(!app.agent_running());
    assert_eq!(app.queued_request_count(), 1);
    assert_eq!(
        app.state().queued_inputs,
        ["steer during error", "next turn after error"]
    );
    assert!(!has_started_turn(&app.drain_engine_sends()));
    assert_eq!(
        app.working_probe().last_outcome(),
        Some(smelt_harness::session::working::TurnOutcome::Failed)
    );
    assert_eq!(
        app.public_status_state_reason(),
        (
            smelt_control::public_status::PublicState::NeedsAttention,
            Some(smelt_control::public_status::PublicReason::Error)
        )
    );
    assert!(recorded_turn_end(&mut app)
        .get::<bool>("cancelled")
        .unwrap());
}

#[test]
fn queued_program_input_runs_after_a_turn_that_ends_early() {
    let failed = protocol::EngineEvent::Turn(TurnEvent::TurnError {
        message: "connection failed".into(),
        kind: None,
        retry_at_ms: None,
    });
    for failure in [None, Some(failed)] {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.eval_lua::<()>(
            "smelt.spawn(function() smelt.sessions.current():submit('from a program') end)",
        )
        .unwrap();
        let deadline = smelt_test_support::wait::deadline();
        while app.state().queued_inputs.is_empty() {
            app.advance_lua(deadline, "queued submission");
        }
        assert_eq!(app.state().queued_inputs, ["from a program"]);

        match failure {
            Some(error) => app.feed_one(SourceEvent::engine(error)),
            None => app.cancel(),
        }

        app.session.start_next_queued_input_if_idle();
        app.wait_for_turn_dispatch();
        assert!(app.state().queued_inputs.is_empty());
        let started = app
            .drain_engine_sends()
            .into_iter()
            .find_map(|command| match command {
                protocol::UiCommand::StartTurn(turn) => Some(turn.input.provider_content()),
                _ => None,
            });
        assert_eq!(started.unwrap().text_content(), "from a program");
    }
}

#[test]
fn context_limit_error_points_at_compact() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "Context limit reached.".to_string(),
            kind: Some(protocol::ModelErrorKind::ContextWindow),
            retry_at_ms: None,
        },
    )));

    let summary = app.toast().map(|notification| notification.summary);
    assert_eq!(
        summary.as_deref(),
        Some("Context limit reached. Run /compact to retry.")
    );
}

#[test]
fn a_failed_turn_keeps_the_time_it_took() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.feed_one(SourceEvent::Tick(5_000));

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "connection lost".into(),
            kind: None,
            retry_at_ms: None,
        },
    )));

    let metas = &app.session.conversation.session().turn_metas;
    let saved = metas.last().map(|(_, meta)| meta.elapsed_ms);
    assert_eq!(saved, Some(5_000));
    let shown = app.session.working.turn_meta().map(|meta| meta.elapsed_ms);
    assert_eq!(shown, Some(5_000));
}

#[test]
fn public_status_cancelled_turn_is_idle_interrupted() {
    let mut app = TestApp::builder().build();
    app.set_terminal_focus(false);
    app.start_turn(1);

    app.discard_turn(smelt_harness::session::turn::TurnEnd::Cancelled);
    let (state, reason) = app.public_status_state_reason();
    assert_eq!(state, smelt_control::public_status::PublicState::Idle);
    assert_eq!(
        reason,
        Some(smelt_control::public_status::PublicReason::Interrupted)
    );
}

#[test]
fn turn_end_reports_a_turn_the_user_left() {
    type Leave = fn(&mut TestApp);
    let ways: [(&str, Leave); 2] = [
        ("rewind", |app| app.rewind_to_start()),
        ("quit", |app| {
            app.finalize_graceful_shutdown().unwrap();
        }),
    ];
    for (how, leave) in ways {
        let mut app = TestApp::builder().build();
        app.run_session_lua(
            r#"
            ends = {}
            smelt.events.on("turn_end", function(event) table.insert(ends, event.cancelled) end)
            "#,
        )
        .unwrap();
        app.start_submitted_turn("hello");

        leave(&mut app);

        assert!(!app.agent_running(), "{how}");
        app.run_session_lua("assert(#ends == 1 and ends[1] == true, #ends)")
            .unwrap_or_else(|error| panic!("{how}: {error}"));
    }
}

#[test]
fn ctrl_c_quits_from_interrupted_and_interrupted_paused() {
    for paused in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        if paused {
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnError {
                    message: "connection failed".to_string(),
                    kind: Some(protocol::ModelErrorKind::Network),
                    retry_at_ms: None,
                },
            )));
            assert_eq!(
                app.session.intake(),
                smelt_harness::session::status::Intake::Paused
            );
        } else {
            app.discard_turn(smelt_harness::session::turn::TurnEnd::Cancelled);
            assert_eq!(
                app.session.intake(),
                smelt_harness::session::status::Intake::Idle
            );
        }

        app.type_text("draft");
        app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit_requested(), "Ctrl-C should first clear the draft");
        assert!(app.state().prompt_text.is_empty());

        app.clock.advance(std::time::Duration::from_secs(1));
        app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(
            app.quit_requested(),
            "Ctrl-C should quit when paused={paused}"
        );
    }
}

#[test]
fn ctrl_c_quits_while_a_plugin_of_the_ui_is_busy() {
    let mut app = TestApp::builder().build();
    app.run_lua("_G.busy = smelt.work.busy('indexing')");

    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);

    assert!(app.quit_requested());
}

#[test]
fn paused_commands_run_like_interrupted_commands() {
    for paused in [false, true] {
        for busy in ["reject", "queue_command", "queue_request"] {
            let mut app = TestApp::builder().build();
            assert!(app
                .run_session_lua(&format!(
                    r#"_G.paused_command_ran = false
            smelt.cmd.register("paused-command-test", function()
                _G.paused_command_ran = true
            end, {{ busy = {busy:?} }})"#
                ))
                .is_ok());
            app.start_turn(1);
            if paused {
                app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                    TurnEvent::TurnError {
                        message: "connection failed".to_string(),
                        kind: Some(protocol::ModelErrorKind::Network),
                        retry_at_ms: None,
                    },
                )));
                assert_eq!(
                    app.session.intake(),
                    smelt_harness::session::status::Intake::Paused
                );
            } else {
                app.discard_turn(smelt_harness::session::turn::TurnEnd::Cancelled);
            }

            app.type_text("/paused-command-test");
            app.press(KeyCode::Enter);
            assert!(
                app.run_session_lua("assert(_G.paused_command_ran == true)")
                    .is_ok(),
                "paused={paused}, busy={busy}"
            );
            assert!(app.state().queued_inputs.is_empty());
            assert!(
                !app.render_to_frame()
                    .text()
                    .contains("while agent is working"),
                "paused={paused}, busy={busy}"
            );
        }
    }
}

#[test]
fn a_message_after_a_failed_turn_starts_the_next_one() {
    for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
        let mut app = TestApp::builder().build();
        start_canonical_turn(&mut app);
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "connection failed".to_string(),
                kind: Some(protocol::ModelErrorKind::Network),
                retry_at_ms: None,
            },
        )));
        app.wait_for_turn_dispatch();
        let frame = app.render_to_frame().text();
        assert!(frame.contains("enter retry"), "{frame}");

        app.type_text("another approach");
        app.press_mod(KeyCode::Enter, modifiers);
        app.start_next_queued_input_if_idle();
        app.wait_for_turn_dispatch();
        assert!(app.agent_running());
        assert!(app.state().queued_inputs.is_empty());
    }
}

#[test]
fn quota_pause_queues_messages_and_resumes_on_empty_enter() {
    let mut app = TestApp::builder().build();
    start_canonical_turn(&mut app);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "quota exceeded".to_string(),
            kind: Some(protocol::ModelErrorKind::Quota),
            retry_at_ms: None,
        },
    )));
    app.wait_for_turn_dispatch();

    app.type_text("queued turn");
    app.press(KeyCode::Enter);
    assert_eq!(app.state().queued_inputs, vec!["queued turn"]);
    assert_eq!(
        app.session.intake(),
        smelt_harness::session::status::Intake::Paused
    );

    app.type_text("queued request");
    app.press_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    assert!(app.session.queue().has_request());
    assert_eq!(
        app.session.intake(),
        smelt_harness::session::status::Intake::Paused
    );

    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}

#[test]
fn lua_submission_reports_its_turn_and_provider_retry_time() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.spawn(function()
            local result, message, details = smelt.sessions.current():submit("review"):wait()
            assert(result == nil and type(message) == "string")
            _G.failure = details
        end)
    "#,
    )
    .unwrap();
    app.settle_lua();
    app.start_next_queued_input_if_idle();
    app.wait_for_turn_dispatch();
    let turn = app.current_turn_id().unwrap();
    quota_error(&mut app, Some(123_000));
    app.drive_lua_tasks();
    let failure: mlua::Table = app.eval_lua("return failure").unwrap();
    assert_eq!(failure.get::<u64>("turn").unwrap(), turn);
    assert_eq!(failure.get::<String>("kind").unwrap(), "quota");
    assert_eq!(failure.get::<u64>("retry_at_ms").unwrap(), 123_000);
}

#[test]
fn only_quota_errors_publish_a_continuation_token() {
    for (kind, name, resumable) in [
        (protocol::ModelErrorKind::Quota, "quota", true),
        (protocol::ModelErrorKind::Network, "network", false),
    ] {
        let mut app = TestApp::builder().build();
        record_turn_end(&mut app);
        app.start_turn(1);

        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "provider error".into(),
                kind: Some(kind),
                retry_at_ms: Some(123_000),
            },
        )));

        let turn_end = recorded_turn_end(&mut app);
        assert!(turn_end.get::<bool>("cancelled").unwrap());
        assert_eq!(
            turn_end
                .get::<Option<String>>("error_kind")
                .unwrap()
                .as_deref(),
            Some(name)
        );
        assert_eq!(
            turn_end.get::<Option<i64>>("retry_at_ms").unwrap(),
            Some(123_000)
        );
        assert_eq!(
            turn_end
                .get::<Option<u64>>("continuation_token")
                .unwrap()
                .is_some(),
            resumable
        );
    }
}

fn run_due_timers(app: &mut TestApp, ms: u64) -> Vec<protocol::UiCommand> {
    app.session.drain_persist_reports();
    app.pump_lua();
    app.feed_one(SourceEvent::Tick(ms));
    app.tick_timers();
    if app.agent_running() || app.session.turn_submission_is_pending() {
        app.wait_for_turn_dispatch();
    }
    app.drain_engine_sends()
}

fn has_started_turn(cmds: &[protocol::UiCommand]) -> bool {
    cmds.iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::StartTurn(_)))
}

fn start_canonical_turn(app: &mut TestApp) -> u64 {
    app.type_text("initial request");
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    let turn_id = app.current_turn_id().expect("canonical turn starts");
    let _ = app.drain_engine_sends();
    turn_id
}

fn clear_goal(app: &mut TestApp) {
    app.run_session_lua(r#"require("smelt.plugins.goal"); require("smelt.goal").clear()"#)
        .unwrap();
}

fn create_auto_goal(app: &mut TestApp, objective: &str) {
    clear_goal(app);
    app.run_session_lua(&format!(
        r#"assert(require("smelt.goal").create({objective:?}, {{ auto_continue = true }}))"#
    ))
    .unwrap();
}

fn isolated_app() -> TestApp {
    with_advancing_clock(TestApp::builder().build())
}

fn with_advancing_clock(mut app: TestApp) -> TestApp {
    // Timer scenarios use the advancing host clock rather than the frozen storybook clock.
    let clock = app.clock.clone();
    for part in app.parts() {
        let clock = clock.clone();
        let lua = &part.lua().lua;
        lua.globals()
            .get::<mlua::Table>("smelt")
            .unwrap()
            .get::<mlua::Table>("time")
            .unwrap()
            .set(
                "now_ms",
                lua.create_function(move |_, ()| Ok(protocol::clock::unix_time_ms(clock.as_ref())))
                    .unwrap(),
            )
            .unwrap();
    }
    app
}

#[test]
fn quota_pause_resumes_without_goal() {
    let mut app = isolated_app();
    // A goal cleared before the turn does not stop the turn's own work.
    create_auto_goal(&mut app, "earlier work");
    clear_goal(&mut app);
    start_canonical_turn(&mut app);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "quota exceeded".to_string(),
            kind: Some(protocol::ModelErrorKind::Quota),
            retry_at_ms: Some(0),
        },
    )));
    app.wait_for_turn_dispatch();

    let cmds = run_due_timers(&mut app, 1300);
    assert!(cmds.iter().any(|cmd| matches!(cmd, protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().is_empty())));
}

#[test]
fn clearing_a_goal_stops_only_its_own_paused_turns() {
    for (queued, goal_turn) in [(false, false), (false, true), (true, true)] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "scoped work");
        if queued {
            // The goal turn waits behind another turn, so it starts from the queue.
            let turn_id = start_canonical_turn(&mut app);
            assert!(app
                .run_session_lua(r#"require("smelt.goal").start("queued goal")"#)
                .is_ok());
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnComplete {
                    turn_id,
                    history: None,
                    meta: None,
                },
            )));
            app.wait_for_turn_dispatch();
        } else if goal_turn {
            assert!(app
                .run_session_lua(r#"require("smelt.goal").start("goal work")"#)
                .is_ok());
            app.wait_for_turn_dispatch();
        } else {
            start_canonical_turn(&mut app);
        }
        assert!(app.agent_running());
        app.drain_engine_sends();
        clear_goal(&mut app);
        quota_error(&mut app, Some(0));
        assert_eq!(
            app.session
                .eval_lua::<Option<String>>("return smelt.engine.state().command")
                .unwrap(),
            goal_turn.then(|| "goal".to_string()),
        );
        assert_eq!(
            has_started_turn(&run_due_timers(&mut app, 1300)),
            !goal_turn,
            "queued={queued} goal_turn={goal_turn}"
        );
    }
}

#[test]
fn auto_continuation_keeps_work_signals_and_status_busy() {
    use smelt_control::public_status::PublicState;

    for goal in [false, true] {
        let mut app = isolated_app();
        clear_goal(&mut app);
        if goal {
            create_auto_goal(&mut app, "finish status continuity test");
        } else {
            app.run_session_lua(r#"smelt.settings.auto_continue = "always""#)
                .unwrap();
        }
        let turn_id = start_canonical_turn(&mut app);
        app.set_terminal_focus(false);
        app.session.record_status_updates();
        assert!(app.run_lua(
            r#"
            _G.work_states = {}
            smelt.signal.on("work_state", function(value)
                table.insert(_G.work_states, value)
            end)
        "#
        ));
        let release = app.pause_persistence();
        app.dispatch_engine_event(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        }));
        app.tick_runtime();
        app.clock.advance(std::time::Duration::from_millis(1199));
        app.tick_runtime();
        assert!(!has_started_turn(&app.drain_engine_sends()));
        assert!(app.run_lua(
            r#"
            assert(smelt.signal.get("work_state") == "working")
            assert(smelt.signal.get("work_label") == "working")
            assert(smelt.signal.get("work_outcome") == "")
        "#
        ));
        app.clock.advance(std::time::Duration::from_millis(1));
        app.tick_runtime();
        app.wait_for_turn_dispatch();
        assert!(has_started_turn(&app.drain_engine_sends()));
        release.send(()).unwrap();
        app.tick_runtime();
        let updates = app.session.status_updates();
        assert!(!updates.is_empty());
        assert!(
            updates
                .iter()
                .all(|update| update.state == PublicState::Busy && update.reason.is_none()),
            "{updates:?}"
        );
        assert!(app.run_lua(
            r#"
            for _, state in ipairs(_G.work_states) do assert(state == "working", state) end
        "#
        ));
    }
}

#[test]
fn stopped_continuation_reports_completion() {
    use smelt_control::public_status::{PublicReason, PublicState};

    for (stop, state, reason) in [
        (
            r#"smelt.settings.auto_continue = "off""#,
            PublicState::NeedsAttention,
            PublicReason::TurnComplete,
        ),
        (
            r#"require("smelt.goal").clear()"#,
            PublicState::NeedsAttention,
            PublicReason::TurnComplete,
        ),
        (
            "smelt.engine.cancel()",
            PublicState::Idle,
            PublicReason::Interrupted,
        ),
    ] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "stop scheduled work");
        let turn_id = start_canonical_turn(&mut app);
        app.set_terminal_focus(false);
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: None,
            },
        )));
        app.wait_for_turn_dispatch();
        app.run_session_lua(stop).unwrap();
        app.pump_lua();
        assert_eq!(app.public_status_state_reason(), (state, Some(reason)));
        assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
    }
}

#[test]
fn scheduled_continuation_follows_session_lifecycle() {
    use smelt_control::public_status::PublicState;

    let config = tempfile::tempdir().unwrap();
    let init = config.path().join("init.lua");
    std::fs::write(&init, "require('smelt.plugins.goal')").unwrap();
    for reset in [false, true] {
        let mut app =
            with_advancing_clock(TestApp::builder().with_config_dir(config.path()).build());
        create_auto_goal(&mut app, "follow session lifecycle");
        let turn_id = start_canonical_turn(&mut app);
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: None,
            },
        )));
        app.wait_for_turn_dispatch();
        if reset {
            app.reset_session();
            app.wait_for_session_lifecycle();
        } else {
            app.reload_lua();
        }
        let mut app = with_advancing_clock(app);
        assert_eq!(
            app.public_status_state_reason(),
            (
                if reset {
                    PublicState::Idle
                } else {
                    PublicState::Busy
                },
                None
            )
        );
        assert_eq!(has_started_turn(&run_due_timers(&mut app, 1300)), !reset);
    }
}

#[test]
fn auto_continue_goal_mode_ignores_sessions_without_goal() {
    let mut app = isolated_app();
    clear_goal(&mut app);
    let turn_id = start_canonical_turn(&mut app);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));

    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
}

#[test]
fn goal_auto_continue_ignores_non_quota_errors() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "finish quota test");
    start_canonical_turn(&mut app);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "network failed".to_string(),
            kind: Some(protocol::ModelErrorKind::Network),
            retry_at_ms: Some(0),
        },
    )));

    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
}

fn quota_error(app: &mut TestApp, retry_at_ms: Option<u64>) {
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "quota exceeded".into(),
            kind: Some(protocol::ModelErrorKind::Quota),
            retry_at_ms,
        },
    )));
    app.wait_for_turn_dispatch();
}

fn complete_background_job(app: &mut TestApp) {
    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "quota-test-job".into(),
            name: None,
            exit_code: Some(0),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });
}

#[test]
fn scheduled_limit_recovery_reports_waiting_until_resume_or_cancellation() {
    use smelt_control::public_status::PublicState;

    for kind in [
        protocol::ModelErrorKind::Quota,
        protocol::ModelErrorKind::RateLimited,
    ] {
        for cancel in [false, true] {
            let mut app = isolated_app();
            start_canonical_turn(&mut app);
            let reset_at_ms = protocol::clock::unix_time_ms(app.clock.as_ref()) + 5_000;
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnError {
                    message: "limit reached".into(),
                    kind: Some(kind),
                    retry_at_ms: Some(reset_at_ms),
                },
            )));
            app.wait_for_turn_dispatch();

            assert_eq!(
                app.public_status_state_reason(),
                (PublicState::Waiting, None)
            );
            assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
            assert_eq!(
                app.public_status_state_reason(),
                (PublicState::Waiting, None)
            );

            if cancel {
                assert!(app.run_session_lua("smelt.engine.cancel()").is_ok());
                assert_ne!(app.public_status_state_reason().0, PublicState::Waiting);
                assert!(!has_started_turn(&run_due_timers(&mut app, 6000)));
            } else {
                assert!(has_started_turn(&run_due_timers(&mut app, 6000)));
                assert_eq!(app.public_status_state_reason(), (PublicState::Busy, None));
            }
        }
    }
}

#[test]
fn quota_pause_without_scheduled_recovery_does_not_report_waiting() {
    for auto_continue in ["off", "goal"] {
        let mut app = isolated_app();
        assert!(app
            .run_session_lua(&format!("smelt.settings.auto_continue = {auto_continue:?}"))
            .is_ok());
        start_canonical_turn(&mut app);
        quota_error(&mut app, (auto_continue == "off").then_some(0));

        assert_ne!(
            app.public_status_state_reason().0,
            smelt_control::public_status::PublicState::Waiting
        );
        assert!(!has_started_turn(&run_due_timers(&mut app, 6000)));
    }
}

#[test]
fn quota_pause_blocks_idle_dispatch_and_keeps_both_queue_stages_visible() {
    let mut app = isolated_app();
    start_canonical_turn(&mut app);
    app.steer("steer after recovery");
    app.type_text("next turn");
    app.press(crossterm::event::KeyCode::Enter);
    let _ = app.drain_engine_sends();
    let reset_at_ms = protocol::clock::unix_time_ms(app.clock.as_ref()) + 3_600_000;
    quota_error(&mut app, Some(reset_at_ms));

    assert!(!app.start_next_queued_input_if_idle());
    assert_eq!(app.state().queued_inputs.len(), 2);
    assert!(app.run_lua(
        r#"
        local rows = smelt.prompt.queued()
        assert(#rows == 2)
        assert(rows[1].kind == "request" and rows[1].text == "steer after recovery")
        assert(rows[2].kind == "turn" and rows[2].text == "next turn")
    "#
    ));
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
}

#[test]
fn rewind_command_resubmits_edited_prompt_before_preserved_queue() {
    for steering in [false, true] {
        let mut app = isolated_app();
        assert!(app.run_lua(
            r#"
        smelt.settings.auto_continue = "off"
        smelt.cmd.register("rewind-first", function()
            local page = assert(smelt.session.rewind_points())
            smelt.session.rewind_to(page.turns[1].history_index)
        end)
    "#
        ));
        app.start_submitted_turn("first request");
        if steering {
            app.steer("queued steering");
        }
        app.type_text("queued follow-up");
        app.press(KeyCode::Enter);
        let release = app.pause_persistence();
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "quota exceeded".into(),
                kind: Some(protocol::ModelErrorKind::Quota),
                retry_at_ms: Some(123_000),
            },
        )));
        app.type_text("/rewind-first");
        app.press(KeyCode::Enter);
        app.drive_lua_tasks();
        app.wait_for_rewind();
        assert_eq!(app.state().prompt_text, "first request");
        let preserved = if steering {
            vec!["queued steering", "queued follow-up"]
        } else {
            vec!["queued follow-up"]
        };
        assert_eq!(app.state().queued_inputs, preserved);
        assert!(!app.start_next_queued_input_if_idle());
        app.drain_engine_sends();
        app.type_text(" edited");
        app.press(KeyCode::Enter);
        release.send(()).unwrap();
        app.wait_for_turn_dispatch();
        assert!(app
            .drain_engine_sends()
            .iter()
            .any(|command| matches!(command,
        protocol::UiCommand::StartTurn(payload)
            if payload.input.provider_content().text_content() == "first request edited")));
        assert_eq!(app.state().queued_inputs, preserved);
    }
}

#[test]
fn rewind_keeps_existing_queue_paused_until_explicit_submission() {
    for pending_persistence in [false, true] {
        let mut app = isolated_app();
        assert!(app.run_lua(r#"smelt.settings.auto_continue = "always""#));
        app.start_submitted_turn("initial request");
        app.flush_persist();
        let history_idx = app
            .session
            .conversation
            .active()
            .unwrap()
            .rewind_history_idx;
        app.steer("queued steering");
        app.push_queued_message("queued follow-up".into());
        let queued = app.state().queued_inputs;
        let release = pending_persistence.then(|| app.pause_persistence());
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "quota exceeded".into(),
                kind: Some(protocol::ModelErrorKind::Quota),
                retry_at_ms: Some(123_000),
            },
        )));
        if !pending_persistence {
            app.wait_for_turn_dispatch();
        }
        let retry_token = app.session.conversation.turns.continuation.unwrap();

        app.rewind_to_history_index(history_idx.expect("the turn has a message"));
        app.wait_for_rewind();

        assert_eq!(app.state().queued_inputs, queued);
        assert_eq!(app.state().prompt_text, "initial request");
        assert!(app.session.conversation.turns.continuation.is_none());
        assert!(!app.session.resume_paused_turn(Some(retry_token)));
        assert!(!app.start_next_queued_input_if_idle());
        app.clear_actions();
        assert!(!has_started_turn(&run_due_timers(&mut app, 124_000)));
        assert_eq!(app.state().queued_inputs, queued);
        assert!(!app.agent_running());

        app.press(crossterm::event::KeyCode::Enter);
        if let Some(release) = release {
            release.send(()).unwrap();
        }
        app.wait_for_turn_dispatch();
        assert!(
            app.agent_running(),
            "explicit Enter must not leave the queue locked"
        );
        assert!(app.session.conversation.turns.pause.is_none());
    }
}

#[test]
fn quota_retry_resumes_original_work_without_consuming_the_turn_queue() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "finish original work");
    start_canonical_turn(&mut app);
    let original_history = app.session_history().to_vec();
    app.feed_one(SourceEvent::Tick(1_000));
    let sent_at_ms = protocol::clock::unix_time_ms(app.clock.as_ref());
    app.steer("pending steering");
    app.push_queued_message("next turn".into());
    let _ = app.drain_engine_sends();
    quota_error(&mut app, Some(0));
    let cmds = run_due_timers(&mut app, 1300);
    assert_eq!(
        cmds.iter()
            .filter(|cmd| matches!(cmd, protocol::UiCommand::StartTurn(_)))
            .count(),
        1
    );
    assert!(cmds.iter().any(|cmd| matches!(cmd, protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().is_empty())));
    assert!(cmds
        .iter()
        .any(|cmd| matches!(cmd, protocol::UiCommand::Steer { input, .. }
        if input.provider_content().text_content() == "pending steering"
            && input.sent_at_ms() == Some(sent_at_ms))));
    assert_eq!(app.state().queued_inputs.len(), 2);
    assert_eq!(app.session_history(), original_history);
}

#[test]
fn quota_resume_preserves_command_scope_across_reload_and_cancellation() {
    let config = tempfile::tempdir().unwrap();
    let init = config.path().join("init.lua");
    std::fs::write(
        &init,
        r#"
        smelt.provider.register("test", {
            type = "openai-compatible", api_base = "https://example.invalid/v1",
            models = { "test-model" },
        })
    "#,
    )
    .unwrap();
    for (manual, cancel) in [(false, false), (true, false), (true, true)] {
        let mut app =
            with_advancing_clock(TestApp::builder().with_config_dir(config.path()).build());
        create_auto_goal(&mut app, "resume scoped request");
        assert!(app
            .run_session_lua(
                r#"
            smelt.engine.submit_command({
                name = "scoped",
                body = "scoped request",
                overrides = {
                    model = smelt.signal.get("model"), temperature = 0.3,
                    reasoning_effort = "high",
                },
            })
        "#
            )
            .is_ok());
        app.wait_for_turn_dispatch();
        assert!(app.agent_running());
        app.push_queued_message("next turn".into());
        let _ = app.drain_engine_sends();
        quota_error(&mut app, Some(0));
        if cancel {
            assert!(app.run_session_lua("smelt.engine.cancel()").is_ok());
        }
        app.reload_lua();
        let commands = if manual {
            app.press(crossterm::event::KeyCode::Enter);
            app.wait_for_turn_dispatch();
            app.drain_engine_sends()
        } else {
            run_due_timers(&mut app, 1300)
        };
        assert!(app.agent_running(), "{}", app.render_to_frame().text());
        let resumed = commands
            .iter()
            .chain(app.actions().iter().filter_map(|action| {
                if let Action::EngineSend(command) = action {
                    Some(command.as_ref())
                } else {
                    None
                }
            }))
            .find_map(|command| match command {
                protocol::UiCommand::StartTurn(payload)
                    if payload.input.provider_content().is_empty() =>
                {
                    Some(payload)
                }
                _ => None,
            })
            .expect("resumed request");
        assert_eq!(resumed.model_target.config.temperature, Some(0.3));
        assert_eq!(resumed.reasoning_effort, protocol::ReasoningEffort::High);
        assert_eq!(app.state().queued_inputs, vec!["next turn"]);
        let frame = app.render_to_frame().text();
        assert!(!frame.lines().any(|line| line.trim() == "/"), "{frame}");

        let turn_id = app.current_turn_id().unwrap();
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: None,
            },
        )));
        app.wait_for_turn_dispatch();
        assert!(app.drain_engine_sends().iter().any(
            |cmd| matches!(cmd, protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().text_content() == "next turn"
                    && payload.model_target.config.temperature != Some(0.3))
        ));
    }
}

#[test]
fn quota_resume_uses_updated_global_settings_only_without_command_overrides() {
    for scoped in [false, true] {
        let mut app = isolated_app();
        let original = app.session.core.config.available_models[0].clone();
        let mut alternate = original.clone();
        alternate.key = "test/alternate-model".into();
        alternate.model_name = "alternate-model".into();
        app.set_available_models(vec![original.clone(), alternate]);
        assert!(app
            .run_session_lua(&format!(
                r#"
            smelt.engine.submit_command({{
                name = "scoped",
                body = "scoped request",
                overrides = {{
                    model = {scoped} and smelt.signal.get("model") or nil,
                    reasoning_effort = {scoped} and "high" or nil,
                }},
            }})
        "#
            ))
            .is_ok());
        app.wait_for_turn_dispatch();
        assert!(app.agent_running());
        quota_error(&mut app, Some(0));
        app.apply_model("test/alternate-model", true);
        assert!(app.run_session_lua(r#"smelt.reasoning.set("low")"#).is_ok());
        app.press(crossterm::event::KeyCode::Enter);
        app.wait_for_turn_dispatch();
        let expected_model = if scoped {
            original.model_name.as_str()
        } else {
            "alternate-model"
        };
        let expected_effort = if scoped {
            protocol::ReasoningEffort::High
        } else {
            protocol::ReasoningEffort::Low
        };
        assert!(app.drain_engine_sends().iter().any(
            |command| matches!(command, protocol::UiCommand::StartTurn(payload)
                if payload.input.provider_content().is_empty()
                    && payload.model_target.model == expected_model
                    && payload.reasoning_effort == expected_effort)
        ));
    }
}

#[test]
fn cancelling_quota_pause_also_cancels_foreground_busy_work() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "cancel foreground work");
    start_canonical_turn(&mut app);
    app.push_queued_message("keep queued".into());
    quota_error(&mut app, Some(0));
    app.run_session_lua(r#"_G.quota_busy = smelt.work.busy("foreground work")"#)
        .unwrap();
    app.press(crossterm::event::KeyCode::Esc);
    app.press(crossterm::event::KeyCode::Esc);
    app.run_session_lua("assert(smelt.work.is_busy())").unwrap();
    assert!(app.state().queued_inputs.is_empty());
    assert_eq!(app.state().prompt_text, "keep queued");

    app.press(crossterm::event::KeyCode::Esc);
    app.press(crossterm::event::KeyCode::Esc);
    app.run_session_lua("assert(not smelt.work.is_busy())")
        .unwrap();
    assert!(!has_started_turn(&run_due_timers(&mut app, 300_000)));
    assert!(app.run_lua("smelt.prompt.set_text('')"));
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}

#[test]
fn cancelling_from_quota_turn_end_does_not_finalize_the_turn_twice() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "cancel from a callback");
    app.run_session_lua(
        r#"
        _G.quota_turn_ends = 0
        smelt.events.on("turn_end", function(ev)
            _G.quota_turn_ends = _G.quota_turn_ends + 1
            if ev.error_kind == "quota" then
                _G.quota_busy = smelt.work.busy("foreground work")
                local guard = smelt.guard("turn")
                smelt.engine.cancel()
                assert(not guard:alive())
            end
        end)
    "#,
    )
    .unwrap();
    start_canonical_turn(&mut app);
    app.push_queued_message("keep queued".into());
    quota_error(&mut app, Some(0));
    app.run_session_lua(
        r#"
        assert(_G.quota_turn_ends == 1)
        local state = smelt.engine.state()
        assert(state.paused and state.error_kind == "quota" and state.continuation_token == nil)
        assert(not smelt.work.is_busy())
    "#,
    )
    .unwrap();
    assert_eq!(
        app.working_probe().last_outcome(),
        Some(smelt_harness::session::working::TurnOutcome::Failed)
    );
    assert!(!has_started_turn(&run_due_timers(&mut app, 300_000)));
    assert_eq!(app.state().queued_inputs, vec!["keep queued"]);
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}

#[test]
fn quota_recovery_resumes_at_the_reported_reset_and_then_backs_off() {
    for kind in [
        protocol::ModelErrorKind::Quota,
        protocol::ModelErrorKind::RateLimited,
    ] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "wait for the reset");
        start_canonical_turn(&mut app);
        let reset = protocol::clock::unix_time_ms(app.clock.as_ref()) + 150_000;
        quota_error(&mut app, Some(reset));
        assert!(!has_started_turn(&run_due_timers(&mut app, 150_999)));
        assert!(has_started_turn(&run_due_timers(&mut app, 1)));
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "provider limit".into(),
                kind: Some(kind),
                retry_at_ms: None,
            },
        )));
        app.wait_for_turn_dispatch();
        assert!(app
            .run_session_lua(r#"smelt.settings.auto_continue = "off""#)
            .is_ok());
        app.reload_lua();
        assert!(app
            .run_session_lua(r#"smelt.settings.auto_continue = "goal""#)
            .is_ok());
        assert!(!has_started_turn(&run_due_timers(&mut app, 59_999)));
        assert!(has_started_turn(&run_due_timers(&mut app, 1)));
        quota_error(&mut app, None);
        assert!(!has_started_turn(&run_due_timers(&mut app, 119_999)));
        assert!(has_started_turn(&run_due_timers(&mut app, 1)));
    }
}

#[test]
fn quota_retry_starts_at_its_deadline_while_the_writer_is_paused() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "retain reset while finalizing");
    start_canonical_turn(&mut app);
    let reset = protocol::clock::unix_time_ms(app.clock.as_ref()) + 150_000;
    quota_error(&mut app, Some(reset));
    assert!(has_started_turn(&run_due_timers(&mut app, 151_000)));

    let release = app.pause_persistence();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "provider limit".into(),
            kind: Some(protocol::ModelErrorKind::Quota),
            retry_at_ms: None,
        },
    )));
    app.feed_one(SourceEvent::Tick(59_999));
    app.tick_timers();
    assert!(!has_started_turn(&app.drain_engine_sends()));
    app.feed_one(SourceEvent::Tick(1));
    app.tick_timers();
    assert!(app.working_probe().is_live());
    app.wait_for_turn_dispatch();
    let commands = app.drain_engine_sends();
    assert_eq!(
        commands
            .iter()
            .filter(|command| matches!(command, protocol::UiCommand::StartTurn(_)))
            .count(),
        1
    );
    release.send(()).unwrap();
    assert!(!has_started_turn(&run_due_timers(&mut app, 250)));
}

#[test]
fn quota_without_reset_requires_manual_resume_even_in_always_mode() {
    let mut app = isolated_app();
    assert!(app.run_lua(r#"smelt.settings.auto_continue = "always""#));
    start_canonical_turn(&mut app);
    app.push_queued_message("next turn".into());
    quota_error(&mut app, None);
    assert!(!has_started_turn(&run_due_timers(&mut app, 60_000)));
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    assert!(app.drain_engine_sends().iter().any(|cmd| matches!(cmd,
        protocol::UiCommand::StartTurn(payload) if payload.input.provider_content().is_empty())));
    assert_eq!(app.state().queued_inputs.len(), 1);
}

#[test]
fn quota_retry_waits_for_busy_work_without_losing_the_continuation() {
    for (reset_delay, first_attempt_delay) in [(0, 1300), (3_600_000, 3_601_000)] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "wait for idle");
        start_canonical_turn(&mut app);
        let reset = protocol::clock::unix_time_ms(app.clock.as_ref()) + reset_delay;
        quota_error(&mut app, Some(reset));
        app.run_session_lua(r#"_G.quota_busy = smelt.work.busy("background work")"#)
            .unwrap();
        assert!(!has_started_turn(&run_due_timers(
            &mut app,
            first_attempt_delay
        )));
        app.run_session_lua("_G.quota_busy:remove()").unwrap();
        assert!(has_started_turn(&run_due_timers(&mut app, 300)));
        quota_error(&mut app, Some(reset));
        assert!(!has_started_turn(&run_due_timers(&mut app, 59_999)));
        assert!(has_started_turn(&run_due_timers(&mut app, 1)));
    }
}

#[test]
fn normal_auto_continue_waits_for_background_busy_token() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "wait for background work");
    let turn_id = start_canonical_turn(&mut app);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));
    app.wait_for_turn_dispatch();
    assert!(app
        .run_session_lua(r#"_G.quota_busy = smelt.work.busy("background work")"#)
        .is_ok());
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
    assert!(app.run_session_lua("_G.quota_busy:remove()").is_ok());
    assert!(has_started_turn(&run_due_timers(&mut app, 300)));
}

#[test]
fn background_completion_cannot_bypass_quota_pause_and_is_not_lost() {
    for before_error in [false, true] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "resume with process result");
        start_canonical_turn(&mut app);
        if before_error {
            complete_background_job(&mut app);
        }
        quota_error(&mut app, Some(0));
        if !before_error {
            complete_background_job(&mut app);
        }
        assert!(!app.agent_running());
        assert!(!has_started_turn(&app.drain_engine_sends()));
        assert!(has_started_turn(&run_due_timers(&mut app, 1300)));
        let history = app.session_snapshot().history;
        assert_eq!(
            history
                .iter()
                .filter_map(protocol::HistoryItem::as_note)
                .filter(|note| note.text().contains("quota-test-job"))
                .count(),
            1
        );
    }
}

#[test]
fn background_follow_up_invalidates_old_auto_continue_timer() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "handle background result");
    let turn_id = start_canonical_turn(&mut app);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));
    complete_background_job(&mut app);
    app.wait_for_turn_dispatch();
    assert!(has_started_turn(&app.drain_engine_sends()));
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
    let turn_id = app.current_turn_id().unwrap();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));
    app.wait_for_turn_dispatch();
    assert!(has_started_turn(&run_due_timers(&mut app, 1300)));
}

#[test]
fn changing_auto_continue_setting_updates_quota_wait() {
    let mut app = isolated_app();
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = "always""#)
        .is_ok());
    start_canonical_turn(&mut app);
    quota_error(&mut app, Some(0));
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = "off""#)
        .is_ok());
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = "always""#)
        .is_ok());
    assert!(has_started_turn(&run_due_timers(&mut app, 1300)));
}

#[test]
fn repeated_expired_quota_deadline_keeps_backoff_across_reload() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "bounded quota recovery");
    start_canonical_turn(&mut app);
    quota_error(&mut app, Some(0));
    assert!(has_started_turn(&run_due_timers(&mut app, 1300)));
    quota_error(&mut app, Some(0));
    assert!(!has_started_turn(&run_due_timers(&mut app, 30_000)));

    let generation = app.lua_probe().id();
    app.type_text("/reload");
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_workspace();
    assert_eq!(app.lua_probe().id(), generation + 1);
    assert!(!has_started_turn(&run_due_timers(&mut app, 29_999)));
    assert!(has_started_turn(&run_due_timers(&mut app, 1)));
    quota_error(&mut app, Some(0));
    assert!(!has_started_turn(&run_due_timers(&mut app, 119_999)));
    assert!(has_started_turn(&run_due_timers(&mut app, 1)));
}

#[test]
fn quota_retry_backs_off_to_five_minutes_once_the_reset_has_passed() {
    for kind in [
        protocol::ModelErrorKind::Quota,
        protocol::ModelErrorKind::RateLimited,
    ] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "keep trying after the reset");
        start_canonical_turn(&mut app);
        app.push_queued_message("keep queued".into());
        for delay in [1_200, 60_000, 120_000, 240_000, 300_000] {
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnError {
                    message: "provider limit".into(),
                    kind: Some(kind),
                    retry_at_ms: Some(0),
                },
            )));
            app.wait_for_turn_dispatch();
            assert!(!has_started_turn(&run_due_timers(&mut app, delay - 1)));
            let cmds = run_due_timers(&mut app, 1);
            assert_eq!(
                cmds.iter()
                    .filter(|cmd| matches!(cmd, protocol::UiCommand::StartTurn(_)))
                    .count(),
                1,
                "retry after {delay}ms"
            );
            assert_eq!(app.state().queued_inputs, vec!["keep queued"]);
        }
    }
}

#[test]
fn quota_recovery_follows_the_latest_reported_reset() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "follow the reset");
    start_canonical_turn(&mut app);
    let now = protocol::clock::unix_time_ms(app.clock.as_ref());
    let reset = now + 150_000;
    quota_error(&mut app, Some(reset));
    assert!(has_started_turn(&run_due_timers(&mut app, 151_000)));
    quota_error(&mut app, Some(now + 3_600_000));
    assert!(!has_started_turn(&run_due_timers(&mut app, 3_449_999)));
    assert!(has_started_turn(&run_due_timers(&mut app, 1)));

    quota_error(&mut app, Some(reset));
    assert!(!has_started_turn(&run_due_timers(&mut app, 59_999)));
    assert!(has_started_turn(&run_due_timers(&mut app, 1)));
}

#[test]
fn quota_retry_keeps_its_reset_across_policy_changes_and_reload() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "preserve the next attempt");
    start_canonical_turn(&mut app);
    let now = protocol::clock::unix_time_ms(app.clock.as_ref());
    quota_error(&mut app, Some(now + 3_600_000));
    assert!(!has_started_turn(&run_due_timers(&mut app, 30_000)));
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = "off""#)
        .is_ok());
    assert!(!has_started_turn(&run_due_timers(&mut app, 10_000)));
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = "goal""#)
        .is_ok());
    assert!(!has_started_turn(&run_due_timers(&mut app, 10_000)));
    app.reload_lua();
    assert!(!has_started_turn(&run_due_timers(&mut app, 3_550_999)));
    assert!(has_started_turn(&run_due_timers(&mut app, 1)));
}

#[test]
fn cancelling_quota_retry_clears_the_schedule_without_losing_queued_work() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "cancel periodic retries");
    start_canonical_turn(&mut app);
    app.push_queued_message("keep queued".into());
    let reset = protocol::clock::unix_time_ms(app.clock.as_ref()) + 3_600_000;
    quota_error(&mut app, Some(reset));
    assert!(has_started_turn(&run_due_timers(&mut app, 3_601_000)));
    quota_error(&mut app, Some(reset));
    assert!(app.run_session_lua("smelt.engine.cancel()").is_ok());
    complete_background_job(&mut app);
    app.reload_lua();
    assert!(!has_started_turn(&run_due_timers(&mut app, 3_600_000)));
    assert_eq!(app.state().queued_inputs, vec!["keep queued"]);
    assert!(!app.start_next_queued_input_if_idle());
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
}

#[test]
fn quota_recovery_starts_fresh_after_success_or_manual_resume() {
    for manual in [false, true] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "reset recovered backoff");
        start_canonical_turn(&mut app);
        let reset = protocol::clock::unix_time_ms(app.clock.as_ref()) + 3_600_000;
        quota_error(&mut app, Some(reset));
        assert!(has_started_turn(&run_due_timers(&mut app, 3_601_000)));
        if manual {
            quota_error(&mut app, Some(reset));
            app.press(crossterm::event::KeyCode::Enter);
            app.wait_for_turn_dispatch();
        } else {
            let turn_id = app.current_turn_id().unwrap();
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnComplete {
                    turn_id,
                    history: None,
                    meta: None,
                },
            )));
            start_canonical_turn(&mut app);
        }
        app.drain_engine_sends();
        quota_error(&mut app, Some(reset));
        assert!(!has_started_turn(&run_due_timers(&mut app, 1_199)));
        assert!(has_started_turn(&run_due_timers(&mut app, 1)));
    }
}

#[test]
fn resuming_turn_keeps_the_pause_status_until_output_arrives() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "stay paused while probing");
    start_canonical_turn(&mut app);
    assert!(app
        .run_session_lua(
            r#"
        _G.phases = {}
        smelt.signal.on("auto_continue_status", function(status)
            _G.phases[#_G.phases + 1] = status and status.phase or "none"
        end)
    "#
        )
        .is_ok());
    quota_error(&mut app, Some(0));
    assert!(has_started_turn(&run_due_timers(&mut app, 1_200)));
    let resuming = app.render_to_frame().text();
    assert!(
        resuming.contains("quota exceeded · resuming now"),
        "{resuming}"
    );

    quota_error(&mut app, Some(0));
    assert!(has_started_turn(&run_due_timers(&mut app, 120_000)));
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "back".into(),
        },
    )));
    assert!(app
        .run_session_lua(
            r#"
        assert(smelt.signal.get("auto_continue_status") == nil)
        assert(table.concat(_G.phases, ",")
            == "scheduled,resuming,scheduled,resuming,none", table.concat(_G.phases, ","))
    "#
        )
        .is_ok());
}

#[test]
fn paused_turn_resumes_when_the_provider_usage_has_room() {
    for (used, resumes) in [(100, false), (40, true)] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "notice an early reset");
        start_canonical_turn(&mut app);
        assert!(app
            .run_session_lua(&format!(
                r#"
            require("smelt.usage_provider").detect = function()
                return "codex", "Codex", ""
            end
            smelt.auth.managed_usage = function()
                return {{ limits = {{ {{ label = "5h limit", used = {used}, limit = 100 }} }} }}
            end
        "#
            ))
            .is_ok());
        let reset = protocol::clock::unix_time_ms(app.clock.as_ref()) + 3_600_000;
        quota_error(&mut app, Some(reset));
        assert!(!has_started_turn(&run_due_timers(&mut app, 299_999)));
        assert!(!has_started_turn(&run_due_timers(&mut app, 1)));
        app.drive_lua_tasks();
        assert_eq!(has_started_turn(&run_due_timers(&mut app, 1_000)), resumes);
        if resumes {
            // A usage report that was wrong once is not trusted again for this pause.
            quota_error(&mut app, Some(reset));
            assert!(!has_started_turn(&run_due_timers(&mut app, 300_000)));
            app.drive_lua_tasks();
            assert!(!has_started_turn(&run_due_timers(&mut app, 1_000)));
        }
    }
}

#[test]
fn session_change_invalidates_a_scheduled_quota_retry() {
    let mut app = isolated_app();
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = "always""#)
        .is_ok());
    start_canonical_turn(&mut app);
    quota_error(&mut app, Some(0));
    app.reset_session();
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
    assert!(app
        .run_session_lua(r#"assert(not smelt.engine.state().paused)"#)
        .is_ok());
}

#[test]
fn cancellation_after_completion_prevents_auto_continue_and_background_restart() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "cancel completed turn continuation");
    let turn_id = start_canonical_turn(&mut app);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));
    assert!(app.run_session_lua("smelt.engine.cancel()").is_ok());
    complete_background_job(&mut app);
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
}

#[test]
fn nearby_quota_and_rate_limit_resets_preempt_the_first_periodic_retry() {
    for kind in [
        protocol::ModelErrorKind::Quota,
        protocol::ModelErrorKind::RateLimited,
    ] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "wait for the reset");
        start_canonical_turn(&mut app);
        let now = protocol::clock::unix_time_ms(app.clock.as_ref());
        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnError {
                message: "provider limit".into(),
                kind: Some(kind),
                retry_at_ms: Some(now + 5_000),
            },
        )));
        app.wait_for_turn_dispatch();
        assert!(!has_started_turn(&run_due_timers(&mut app, 5_999)));
        assert!(has_started_turn(&run_due_timers(&mut app, 1)));
        assert!(!has_started_turn(&run_due_timers(&mut app, 10_000)));
    }
}

#[test]
fn auto_continue_waits_while_the_user_writes_a_prompt() {
    for paused in [false, true] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "wait for the user");
        let turn_id = start_canonical_turn(&mut app);
        if paused {
            quota_error(&mut app, Some(0));
        } else {
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnComplete {
                    turn_id,
                    history: None,
                    meta: None,
                },
            )));
        }
        app.wait_for_turn_dispatch();
        app.type_text("draft");
        app.sync();
        assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
        assert!(app.run_lua("smelt.prompt.set_text('')"));
        app.sync();
        assert!(has_started_turn(&run_due_timers(&mut app, 300)));
    }
}

#[test]
fn double_escape_stops_quota_retry_but_empty_enter_can_still_resume() {
    for vim in [false, true] {
        let mut app = isolated_app();
        assert!(app
            .run_session_lua(&format!("smelt.settings.vim = {vim}"))
            .is_ok());
        create_auto_goal(&mut app, "manual recovery");
        start_canonical_turn(&mut app);
        quota_error(&mut app, Some(0));
        app.press(crossterm::event::KeyCode::Esc);
        app.press(crossterm::event::KeyCode::Esc);
        assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
        assert!(app.state().queued_inputs.is_empty());
        assert!(app
            .run_session_lua(
                r#"
            local status = smelt.signal.get("auto_continue_status")
            assert(status.kind == "quota" and status.phase == "paused")
            assert(status.next_attempt_at_ms == nil)
            "#
            )
            .is_ok());
        app.press(crossterm::event::KeyCode::Enter);
        app.wait_for_turn_dispatch();
        assert!(app.agent_running());
        assert!(app.state().queued_inputs.is_empty());
    }
}

#[test]
fn quota_pause_status_redraws_on_deadline_and_cancellation() {
    let mut app = isolated_app();
    app.run_session_lua(r#"smelt.settings.auto_continue = "always""#)
        .unwrap();
    start_canonical_turn(&mut app);
    let now = protocol::clock::unix_time_ms(app.clock.as_ref());
    quota_error(&mut app, Some(now + 5_000));
    assert!(app.run_lua(
        r#"
        local status = smelt.signal.get("auto_continue_status")
        assert(status.kind == "quota" and status.phase == "scheduled")
        assert(status.next_attempt_at_ms == smelt.time.now_ms() + 6000)
        _G.quota_status_updates = 0
        smelt.signal.on("auto_continue_status", function()
            _G.quota_status_updates = _G.quota_status_updates + 1
        end)
    "#
    ));
    app.run_session_lua(
        r#"
        require("smelt.auto_continue").refresh()
        require("smelt.auto_continue").refresh()
        _G.busy = smelt.work.busy("background work")
        "#,
    )
    .unwrap();
    assert!(app.run_lua("assert(_G.quota_status_updates == 0)"));
    let scheduled = app.render_to_frame().text();
    assert!(
        scheduled.contains("quota exceeded · resuming at"),
        "{scheduled}"
    );

    assert!(!has_started_turn(&run_due_timers(&mut app, 6_000)));
    let due = app.render_to_frame().text();
    assert!(due.contains("quota exceeded · resuming when idle"), "{due}");
    assert!(!due.contains("resuming at"), "{due}");
    assert!(app.run_lua(
        r#"
        assert(smelt.signal.get("auto_continue_status").phase == "waiting_for_idle")
        assert(_G.quota_status_updates == 1)
    "#
    ));

    assert!(app.run_lua("smelt.engine.cancel()"));
    let cancelled = app.render_to_frame().text();
    assert!(
        cancelled.contains("quota exceeded · enter retry"),
        "{cancelled}"
    );
    assert!(!cancelled.contains("resuming"), "{cancelled}");
    assert!(app.run_lua(
        r#"
        local status = smelt.signal.get("auto_continue_status")
        assert(status.phase == "paused" and status.next_attempt_at_ms == nil)
        assert(_G.quota_status_updates == 2)
        smelt.prompt.set_text("")
    "#
    ));
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    let resumed = app.render_to_frame().text();
    assert!(!resumed.contains("quota exceeded"), "{resumed}");
    assert!(app.run_lua("assert(smelt.signal.get('auto_continue_status') == nil)"));
}

#[test]
fn withdrawing_queued_goal_creation_does_not_activate_or_replace_a_goal() {
    for existing_goal in [false, true] {
        for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
            let mut app = isolated_app();
            assert!(app.run_session_lua("require('smelt.plugins.goal')").is_ok());
            if existing_goal {
                assert!(app
                    .run_session_lua(
                        r#"
                        local goal = require("smelt.goal")
                        assert(goal.create("original objective", { auto_continue = false }))
                        assert(goal.pause())
                    "#,
                    )
                    .is_ok());
            }
            let turn_id = start_canonical_turn(&mut app);
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TextDelta {
                    delta: "Working on the original request".into(),
                },
            )));
            app.type_text("/goal withdrawn objective");
            app.press_mod(KeyCode::Enter, modifiers);
            app.press(KeyCode::Esc);
            if modifiers == KeyModifiers::CONTROL {
                app.answer_withdraw();
            }
            assert_eq!(app.state().prompt_text, "/goal withdrawn objective");
            app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert!(app.state().prompt_text.is_empty());
            assert!(app.state().queued_inputs.is_empty());
            assert_eq!(app.current_turn_id(), Some(turn_id));
            assert!(app.agent_running());
            assert!(app
                .run_session_lua(if existing_goal {
                    r#"
                    local current = assert(require("smelt.goal").current())
                    assert(current.objective == "original objective")
                    assert(current.state == "paused" and not current.auto_continue)
                "#
                } else {
                    r#"assert(require("smelt.goal").current() == nil)"#
                })
                .is_ok());
            app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                TurnEvent::TurnComplete {
                    turn_id,
                    history: None,
                    meta: None,
                },
            )));
            assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
            assert!(!app.agent_running());
        }
    }
}

#[test]
fn goal_stop_controls_while_running_prevent_auto_continuation_after_turn_end() {
    for command in [
        "auto off",
        "pause",
        "block waiting",
        "done",
        "clear",
        "stop",
    ] {
        for quota in [false, true] {
            let mut app = isolated_app();
            assert!(app.run_session_lua("require('smelt.plugins.goal')").is_ok());
            app.type_text("/goal finish the current work");
            app.press(KeyCode::Enter);
            app.wait_for_turn_dispatch();
            let turn_id = app.current_turn_id().expect("goal starts a turn");
            let _ = app.drain_engine_sends();

            app.type_text(&format!("/goal {command}"));
            app.press(KeyCode::Enter);
            assert!(app.state().queued_inputs.is_empty(), "{command}");
            assert_eq!(app.current_turn_id(), Some(turn_id));
            assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));

            if quota {
                quota_error(&mut app, Some(0));
            } else {
                app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
                    TurnEvent::TurnComplete {
                        turn_id,
                        history: None,
                        meta: None,
                    },
                )));
            }
            assert!(
                !has_started_turn(&run_due_timers(&mut app, 1300)),
                "/goal {command} must prevent auto-continuation (quota={quota})"
            );
            assert!(!app.agent_running());
        }
    }
}

#[test]
fn goal_resume_controls_while_running_continue_only_after_turn_end() {
    for command in ["resume", "auto on"] {
        let mut app = isolated_app();
        assert!(app.run_session_lua("require('smelt.plugins.goal')").is_ok());
        app.type_text("/goal finish the current work");
        app.press(KeyCode::Enter);
        app.wait_for_turn_dispatch();
        let turn_id = app.current_turn_id().expect("goal starts a turn");
        app.type_text("/goal pause");
        app.press(KeyCode::Enter);
        let _ = app.drain_engine_sends();

        app.type_text(&format!("/goal {command}"));
        app.press(KeyCode::Enter);
        assert!(app.state().queued_inputs.is_empty());
        assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
        assert_eq!(app.current_turn_id(), Some(turn_id));

        app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
            TurnEvent::TurnComplete {
                turn_id,
                history: None,
                meta: None,
            },
        )));
        app.wait_for_turn_dispatch();
        assert!(
            has_started_turn(&run_due_timers(&mut app, 1300)),
            "{command}"
        );
    }
}

#[test]
fn goal_auto_setting_changes_update_a_paused_continuation() {
    let mut app = isolated_app();
    create_auto_goal(&mut app, "change goal policy");
    start_canonical_turn(&mut app);
    quota_error(&mut app, Some(0));
    app.type_text("/goal auto off");
    app.press(KeyCode::Enter);
    assert!(!has_started_turn(&run_due_timers(&mut app, 1300)));
    app.type_text("/goal auto on");
    app.press(KeyCode::Enter);
    assert!(has_started_turn(&run_due_timers(&mut app, 1300)));
}

#[test]
fn stale_continuation_tokens_cannot_resume_quota_pauses() {
    let mut app = isolated_app();
    start_canonical_turn(&mut app);
    quota_error(&mut app, Some(0));
    let token = app
        .eval_lua::<u64>("return smelt.engine.state().continuation_token")
        .unwrap();
    assert!(!app.session.resume_paused_turn(Some(token + 1)));
    assert!(app.run_lua("smelt.engine.cancel()"));
    assert!(!app.session.resume_paused_turn(Some(token)));
    assert!(!app.agent_running());
}

#[test]
fn lua_reload_rebuilds_quota_schedule_without_reviving_cancelled_retries() {
    for cancelled in [false, true] {
        let mut app = isolated_app();
        create_auto_goal(&mut app, "reload while paused");
        start_canonical_turn(&mut app);
        let now = protocol::clock::unix_time_ms(app.clock.as_ref());
        quota_error(&mut app, Some(now + 5_000));
        if cancelled {
            assert!(app.run_session_lua("smelt.engine.cancel()").is_ok());
        }
        let generation = app.lua_probe().id();
        app.reload_lua();
        assert_eq!(app.lua_probe().id(), generation + 1);
        assert!(app
            .run_session_lua("assert(smelt.engine.state().paused)")
            .is_ok());
        assert!(!has_started_turn(&run_due_timers(&mut app, 5_999)));
        assert_eq!(has_started_turn(&run_due_timers(&mut app, 1)), !cancelled);
    }
}

#[test]
fn turn_complete_still_chains_queued_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.push_queued_message("next turn after complete".to_string());

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id: 1,
            history: None,
            meta: None,
        },
    )));

    app.wait_for_turn_dispatch();
    assert!(
        app.agent_running(),
        "queued turn should start on clean completion"
    );
    assert!(app.queued_request_count() == 0 || app.state().queued_inputs.is_empty());
}

/// Summaries of the transcript's compaction markers and whether a preview
/// block is showing.
fn compaction_blocks(app: &TestApp) -> (Vec<String>, bool) {
    use smelt_transcript::transcript_model::Block;
    let history = app.tui.transcript.history();
    let mut markers = Vec::new();
    let mut preview = false;
    for id in history.blocks() {
        match history.block(*id) {
            Some(Block::Compacted { summary, .. }) => markers.push(summary.clone()),
            Some(Block::CompactionPreview { .. }) => preview = true,
            _ => {}
        }
    }
    (markers, preview)
}

#[test]
fn native_compaction_shows_its_phase_and_leaves_a_marker() {
    use protocol::CompactionState;
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.engine_event(EngineEvent::ContextTokens { tokens: 27_445 });

    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Started,
    }));
    assert_eq!(app.working_probe().phase_label(), Some("compacting"));
    assert_eq!(compaction_blocks(&app), (Vec::new(), true));

    app.engine_event(EngineEvent::ContextTokens { tokens: 1_192 });
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryAppended {
            turn_id: 1,
            delta: protocol::HistoryDelta::new(
                app.session_snapshot().history.len(),
                vec![protocol::HistoryItem::note(
                    protocol::HistoryNote::compaction(Some(27_445), Some(1_192)),
                )],
            ),
        },
    )));
    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Finished {
            before_tokens: Some(27_445),
            after_tokens: Some(1_192),
        },
    }));
    assert_eq!(app.working_probe().phase_label(), Some("working"));
    assert_eq!(
        app.session.conversation.session().display_context_tokens(),
        Some(1_192)
    );
    assert_eq!(
        compaction_blocks(&app),
        (
            vec!["compacted context: 27.4k -> 1.2k tokens".into()],
            false
        )
    );
}

#[test]
fn failed_native_compaction_returns_to_working() {
    use protocol::CompactionState;
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Started,
    }));
    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Failed {
            message: Some("Could not compact.".into()),
        },
    }));
    assert_eq!(app.working_probe().phase_label(), Some("working"));
    assert_eq!(compaction_blocks(&app), (Vec::new(), false));
    assert!(app.state().notification.is_some(), "the failure is shown");
}

#[test]
fn sending_now_waits_for_native_compaction_to_end() {
    use protocol::{CompactionState, UiCommand};
    let finished = CompactionState::Finished {
        before_tokens: Some(27_445),
        after_tokens: Some(1_192),
    };
    let failed = CompactionState::Failed { message: None };
    for end in [finished, failed] {
        let mut app = TestApp::builder().build();
        app.start_turn(1);
        app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
            state: CompactionState::Started,
        }));
        app.type_text("run next");
        for _ in 0..4 {
            app.press(KeyCode::Enter);
        }
        assert_eq!(app.working_probe().phase_label(), Some("compacting"));
        assert_eq!(app.state().queued_inputs, vec!["run next".to_string()]);
        assert!(!app
            .drain_engine_sends()
            .iter()
            .any(|command| matches!(command, UiCommand::Cancel | UiCommand::StartTurn(_))));

        app.engine_event(EngineEvent::Turn(TurnEvent::Compaction { state: end }));
        app.wait_for_turn_dispatch();
        let commands = app.drain_engine_sends();
        assert!(commands
            .iter()
            .any(|command| matches!(command, UiCommand::Cancel)));
        assert!(commands
            .iter()
            .any(|command| matches!(command, UiCommand::StartTurn(payload)
            if payload.input.provider_content().text_content() == "run next")));
        assert!(app.state().queued_inputs.is_empty());
    }
}

#[test]
fn cancelling_a_native_compaction_drops_the_waiting_interrupt() {
    use protocol::{CompactionState, UiCommand};
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Started,
    }));
    app.type_text("run next");
    for _ in 0..3 {
        app.press(KeyCode::Enter);
    }
    app.press(KeyCode::Esc);
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Cancelled);
    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Stopped,
    }));

    assert!(!app.agent_running());
    assert_eq!(app.state().prompt_text, "run next");
    assert!(!app
        .drain_engine_sends()
        .iter()
        .any(|command| matches!(command, UiCommand::StartTurn(_))));
}

/// Asserts that the limit paused the last turn and that it resumes on its own.
fn assert_quota_pause_resumes(app: &mut TestApp) {
    app.drain_signals_pending();
    let status: Option<String> = app
        .eval_lua(r#"local s = smelt.signal.get("auto_continue_status"); return s and (s.kind .. "/" .. s.phase)"#)
        .unwrap();
    assert!(
        status.as_deref().is_some_and(|s| s.starts_with("quota/")),
        "{status:?}"
    );
    assert!(has_started_turn(&run_due_timers(app, 1300)));
}

/// Completes a canonical turn whose Claude Code session stays open.
fn complete_native_turn(app: &mut TestApp) -> String {
    let turn_id = start_canonical_turn(app);
    let session_id = app.session_snapshot().id;
    native_state(app, &session_id, true, false);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));
    app.wait_for_turn_dispatch();
    assert!(!app.agent_running());
    session_id
}

fn native_state(app: &mut TestApp, session_id: &str, active: bool, working: bool) {
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionState {
        session_id: session_id.into(),
        active,
        working,
    }));
}

fn between_turns(app: &mut TestApp, session_id: &str, event: TurnEvent) {
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionEvent {
        session_id: session_id.into(),
        event: Box::new(EngineEvent::Turn(event)),
    }));
}

#[test]
fn sending_now_waits_for_a_native_compaction_that_began_between_turns() {
    use protocol::{CompactionState, UiCommand};
    let interrupts = |app: &mut TestApp| {
        let commands = app.drain_engine_sends();
        commands
            .iter()
            .any(|command| matches!(command, UiCommand::Cancel))
    };
    let mut app = isolated_app();
    let session_id = complete_native_turn(&mut app);
    native_state(&mut app, &session_id, true, true);
    between_turns(
        &mut app,
        &session_id,
        TurnEvent::Compaction {
            state: CompactionState::Started,
        },
    );
    app.type_text("first");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    app.type_text("second");
    for _ in 0..3 {
        app.press(KeyCode::Enter);
    }
    assert!(!interrupts(&mut app));
    assert_eq!(app.state().queued_inputs, vec!["second".to_string()]);

    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: CompactionState::Stopped,
    }));
    assert!(interrupts(&mut app));
}

#[test]
fn a_native_session_that_ends_while_it_compacts_leaves_no_work_behind() {
    let mut app = isolated_app();
    let turn_id = start_canonical_turn(&mut app);
    let session_id = app.session_snapshot().id;
    native_state(&mut app, &session_id, true, true);
    app.engine_event(EngineEvent::Turn(TurnEvent::Compaction {
        state: protocol::CompactionState::Started,
    }));
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TurnError {
            message: "Claude Code exited".into(),
            kind: None,
            retry_at_ms: None,
        },
    )));
    native_state(&mut app, &session_id, false, false);

    assert!(!app.agent_running(), "turn {turn_id} ended");
    assert!(!app.session.core.busy.is_busy());
    assert_eq!(compaction_blocks(&app), (Vec::new(), false));
}

fn native_quota_error(app: &mut TestApp, session_id: &str) {
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionEvent {
        session_id: session_id.into(),
        event: Box::new(protocol::EngineEvent::Turn(TurnEvent::TurnError {
            message: "quota exceeded".into(),
            kind: Some(protocol::ModelErrorKind::Quota),
            retry_at_ms: Some(0),
        })),
    }));
}

#[test]
fn quota_error_between_turns_pauses_and_resumes() {
    let mut app = isolated_app();
    let turn_id = start_canonical_turn(&mut app);
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: None,
            meta: None,
        },
    )));
    app.wait_for_turn_dispatch();
    assert!(!app.agent_running());

    quota_error(&mut app, Some(0));
    assert_quota_pause_resumes(&mut app);
}

#[test]
fn native_wake_that_hits_quota_pauses_and_resumes() {
    let mut app = isolated_app();
    let session_id = complete_native_turn(&mut app);

    // Claude Code wakes on its own, such as for a finished background shell or
    // another agent's message, and its request hits the quota. The session
    // ends after the error.
    native_state(&mut app, &session_id, true, true);
    native_quota_error(&mut app, &session_id);
    native_state(&mut app, &session_id, false, false);
    app.wait_for_turn_dispatch();
    assert_quota_pause_resumes(&mut app);
}

#[test]
fn native_session_error_does_not_pause_a_turn_started_after_it() {
    let mut app = isolated_app();
    let session_id = complete_native_turn(&mut app);
    app.type_text("next request");
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());

    native_quota_error(&mut app, &session_id);
    assert!(app.agent_running());
    assert!(app.session.conversation.turns.pause.is_none());
}
