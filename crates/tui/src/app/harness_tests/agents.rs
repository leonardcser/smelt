use super::*;
use protocol::TurnEvent;

fn observed(app: &mut TestApp, status: protocol::AgentStatus) -> String {
    let parent = app.session_snapshot().id;
    app.feed_one(SourceEvent::engine(EngineEvent::AgentUpdated {
        session_id: parent.clone(),
        agent: Box::new(protocol::AgentInfo {
            id: "native-child".into(),
            ephemeral: true,
            generation: 1,
            parent_agent_id: None,
            owner: protocol::AgentOwner::ClaudeCode,
            title: "Review fixture".into(),
            task: "Read-only review".into(),
            status,
            background: false,
            call_id: None,
            result: None,
            error: None,
            capabilities: protocol::AgentCapabilities { stop: true },
            usage: None,
            total_tokens: None,
            cost_usd: None,
        }),
    }));
    parent
}

#[test]
fn agent_observation_viewer_shows_nested_tree_tokens_and_agent_errors() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 30);
    let parent = app.session_snapshot().id;
    for (id, owner, title) in [
        ("a", Some("b"), "Grandchild"),
        ("b", Some("z"), "Child"),
        ("z", None, "Root"),
    ] {
        app.feed_one(SourceEvent::engine(EngineEvent::AgentUpdated {
            session_id: parent.clone(),
            agent: Box::new(protocol::AgentInfo {
                id: id.into(),
                ephemeral: true,
                generation: 1,
                parent_agent_id: owner.map(str::to_owned),
                owner: protocol::AgentOwner::ClaudeCode,
                title: title.into(),
                task: "Review".into(),
                status: protocol::AgentStatus::Running,
                background: false,
                call_id: None,
                result: None,
                error: (id == "z").then(|| "Stop refused".into()),
                capabilities: protocol::AgentCapabilities { stop: true },
                usage: None,
                total_tokens: Some(7312),
                cost_usd: None,
            }),
        }));
    }
    app.run_lua_result(
        r#"
        local new_list = smelt.list.new
        agent_list_refreshes = 0
        smelt.list.new = function(opts)
            local list = new_list(opts)
            local replace = list.set_items
            function list:set_items(...)
                agent_list_refreshes = agent_list_refreshes + 1
                return replace(self, ...)
            end
            return list
        end
        require('smelt.plugins.subagents').open()
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    let probe = app.ui_probe();
    let win = probe.win(probe.focus().unwrap()).unwrap();
    let buf = probe.buf(win.buf).unwrap();
    assert!(buf.get_line(0).unwrap().starts_with("●  Root"), "{frame}");
    assert!(
        buf.get_line(1).unwrap().starts_with("└─ ●  Child"),
        "{frame}"
    );
    assert!(
        buf.get_line(2).unwrap().starts_with("   └─ ●  Grandchild"),
        "{frame}"
    );
    assert!(
        buf.get_line(0)
            .unwrap()
            .trim_end()
            .ends_with("7.3k       0s"),
        "{frame}"
    );
    assert!(frame.contains("3 running ─"), "{frame}");
    assert!(frame.contains("Agent: Stop refused"), "{frame}");
    app.press(KeyCode::Char('j'));
    app.feed_one(SourceEvent::engine(EngineEvent::AgentOutput {
        session_id: parent,
        agent_id: "b".into(),
        generation: 1,
        event: Box::new(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "Streaming update".into(),
        })),
    }));
    app.feed_one(SourceEvent::Tick(300));
    app.drive_lua_tasks();
    let probe = app.ui_probe();
    let win = probe.win(probe.focus().unwrap()).unwrap();
    assert_eq!(win.cursor_row(), 1);
    assert_eq!(app.lua_int_global("agent_list_refreshes"), Some(1));
    assert!(app.session_history().is_empty());
    app.press(KeyCode::Esc);
    assert!(app.state().focused_overlay.is_none());
}

fn agent(
    session_id: &str,
    id: &str,
    parent: Option<&str>,
    title: &str,
    status: protocol::AgentStatus,
) -> EngineEvent {
    EngineEvent::AgentUpdated {
        session_id: session_id.into(),
        agent: Box::new(protocol::AgentInfo {
            id: id.into(),
            ephemeral: true,
            generation: 1,
            parent_agent_id: parent.map(str::to_owned),
            owner: protocol::AgentOwner::ClaudeCode,
            title: title.into(),
            task: "Review".into(),
            status,
            background: false,
            call_id: None,
            result: None,
            error: None,
            capabilities: protocol::AgentCapabilities { stop: true },
            usage: None,
            total_tokens: None,
            cost_usd: None,
        }),
    }
}

#[test]
fn agent_observation_viewer_lists_active_agents_first_and_bolds_running_ones() {
    use protocol::AgentStatus::{Completed, Failed, Running};
    let mut app = TestApp::builder().build();
    app.set_terminal_size(110, 30);
    let parent = app.session_snapshot().id;
    for (id, owner, title, status) in [
        ("a", None, "Finished root", Completed),
        ("b", None, "Parent of live", Completed),
        ("c", Some("b"), "Live child", Running),
        ("d", None, "Broken", Failed),
        ("e", None, "Live root", Running),
    ] {
        app.feed_one(SourceEvent::engine(agent(
            &parent, id, owner, title, status,
        )));
    }
    app.run_lua_result("require('smelt.plugins.subagents').open()")
        .unwrap();
    app.drive_lua_tasks();
    let frame = app.render_to_frame();
    let text = frame.text();
    let probe = app.ui_probe();
    let win = probe.win(probe.focus().unwrap()).unwrap();
    let buf = probe.buf(win.buf).unwrap();
    for (row, expected) in [
        "✓  Parent of live",
        "└─ ●  Live child",
        "●  Live root",
        "✓  Finished root",
        "×  Broken",
    ]
    .into_iter()
    .enumerate()
    {
        let line = buf.get_line(row).unwrap();
        assert!(line.starts_with(expected), "row {row}: {line:?}\n{text}");
    }
    assert!(text.contains("2 running · 1 failed ─"), "{text}");
    let bold_at = |name: &str| {
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains(name))
            .unwrap();
        let x = line[..line.find(name).unwrap()].chars().count() as u16;
        frame.style_at(x, y as u16).unwrap().bold
    };
    assert!(!bold_at("Finished root"), "{text}");
    assert!(bold_at("Live root"), "{text}");
    assert!(!bold_at("Broken"), "{text}");
    assert!(!text.contains("ctrl+x stop"), "{text}");
    app.drain_engine_sends();
    app.press(KeyCode::Char('j'));
    app.drive_lua_tasks();
    let text = app.render_to_frame().text();
    assert!(text.contains("transcript · Live child"), "{text}");
    assert!(text.contains("ctrl+x stop"), "{text}");
    app.type_text("dd");
    assert!(sent(&mut app, |command| matches!(command,
        protocol::UiCommand::StopAgent { agent_id, .. } if agent_id == "c")));
    app.press(KeyCode::Char('q'));
    assert!(app.state().focused_overlay.is_none());
}

#[test]
fn agent_observation_viewer_does_not_enable_delegation_or_require_a_parent_turn() {
    let mut app = TestApp::builder().build();
    let parent = observed(&mut app, protocol::AgentStatus::Running);
    app.feed_one(SourceEvent::engine(EngineEvent::AgentOutput {
        session_id: parent.clone(),
        agent_id: "native-child".into(),
        generation: 1,
        event: Box::new(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "Child report marker".into(),
        })),
    }));
    assert!(app.run_lua(
        r#"
        assert(not smelt.agent.fork)
        require('smelt.plugins.subagents').open()
    "#
    ));
    app.drive_lua_tasks();
    assert!(app.state().focused_overlay.is_some());
    assert!(
        app.session_history().is_empty(),
        "child text must not enter parent history"
    );
    assert!(app.run_lua(
        r#"
        local runs = smelt.agent.runs(smelt.session.info().id)
        assert(#runs == 1 and runs[1].owner == 'claude_code')
        assert(runs[1].capabilities.stop)
        assert(smelt.agent.stop(smelt.session.info().id, 'native-child'))
    "#
    ));
    assert!(sent(&mut app, |command| matches!(command,
        protocol::UiCommand::StopAgent { session_id, agent_id, .. } if *session_id == parent && agent_id == "native-child")));
    observed(&mut app, protocol::AgentStatus::Completed);
    app.run_session_lua("assert(not smelt.agent.stop(smelt.session.info().id, 'native-child'))")
        .unwrap();
    app.press(KeyCode::Esc);
    assert!(app.state().focused_overlay.is_none());
}

#[test]
fn a_stopped_agent_shows_stopped_at_once_and_runs_again_when_refused() {
    let mut app = TestApp::builder().build();
    observed(&mut app, protocol::AgentStatus::Running);
    let status = r#"return smelt.agent.runs(smelt.session.info().id)[1].status"#;
    assert!(app
        .run_session_lua("assert(smelt.agent.stop(smelt.session.info().id, 'native-child'))")
        .is_ok());
    let action = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::StopAgent { action, .. } => Some(action),
            _ => None,
        })
        .expect("stop request");
    assert_eq!(app.session.eval_lua::<String>(status).unwrap(), "cancelled");
    assert!(app
        .run_session_lua("assert(not smelt.agent.stop(smelt.session.info().id, 'native-child'))")
        .is_ok());

    // An update that still runs does not show the stop yet.
    observed(&mut app, protocol::AgentStatus::Running);
    assert_eq!(app.session.eval_lua::<String>(status).unwrap(), "cancelled");

    app.feed_one(SourceEvent::engine(EngineEvent::ActionFailed {
        action,
        error: "busy".into(),
    }));
    assert_eq!(app.session.eval_lua::<String>(status).unwrap(), "running");
    let frame = app.render_to_frame().text();
    assert!(frame.contains("cannot stop the agent: busy"), "{frame}");
}

fn native_session(app: &mut TestApp, active: bool, working: bool) -> String {
    let session_id = app.session_snapshot().id;
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionState {
        session_id: session_id.clone(),
        active,
        working,
    }));
    session_id
}

/// Runs a native turn whose parent completes while its session stays open
/// for background agents.
fn native_background_session(app: &mut TestApp) -> String {
    app.start_submitted_turn("work in the background");
    let session_id = native_session(app, true, true);
    assert!(app.finish_turn());
    app.clear_actions();
    session_id
}

fn work_label(app: &mut TestApp) -> String {
    app.tick_signals();
    app.eval_lua(r#"return smelt.signal.get("work_label")"#)
        .expect("work_label")
}

fn started_turn(app: &TestApp) -> bool {
    app.actions().iter().any(|action| {
        matches!(action, Action::EngineSend(command)
            if matches!(command.as_ref(), protocol::UiCommand::StartTurn(_)))
    })
}

#[test]
fn native_turn_keeps_working_until_its_background_agents_settle() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    native_session(&mut app, true, true);
    assert_eq!(work_label(&mut app), "working");
    let since = app.session.core.busy.since();
    assert!(since.is_some());

    assert!(app.finish_turn());
    assert_eq!(work_label(&mut app), "working");
    assert_eq!(
        app.session.core.busy.since(),
        since,
        "the work timer continues past the turn"
    );

    native_session(&mut app, true, false);
    assert_eq!(work_label(&mut app), "");
    assert!(
        app.session.core.native_session.is_some(),
        "an idle native process stays bound to the session"
    );

    native_session(&mut app, false, false);
    assert!(app.session.core.native_session.is_none());
}

#[test]
fn a_prompt_queues_until_the_native_session_finishes_its_own_work() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    assert_eq!(work_label(&mut app), "working");
    app.type_text("next question");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert_eq!(app.queued_texts(), vec!["next question".to_owned()]);
    assert!(!started_turn(&app));

    native_session(&mut app, true, false);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(app.queued_texts().is_empty());
    assert!(started_turn(&app));
}

#[test]
fn enter_on_an_empty_prompt_sends_a_queued_prompt_while_the_native_session_works() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    app.type_text("next question");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(!started_turn(&app));

    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(app.queued_texts().is_empty());
    assert!(started_turn(&app));
}

#[test]
fn enter_on_an_empty_prompt_keeps_a_queued_prompt_while_a_plugin_is_busy() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    app.session.core.busy.push_token("plugin".into());
    app.type_text("next question");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert_eq!(app.queued_texts(), vec!["next question".to_owned()]);
    assert!(!started_turn(&app));
}

#[test]
fn esc_esc_on_a_clean_turn_interrupts_and_spares_native_background_work() {
    let mut app = TestApp::builder().build();
    let session_id = native_background_session(&mut app);
    let now = protocol::clock::unix_time_ms(app.tui.core.clock.as_ref());
    app.feed_one(SourceEvent::engine(native_shell(now, true)));
    native_session(&mut app, true, false);
    app.type_text("next question");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(started_turn(&app));
    app.clear_actions();

    app.press(KeyCode::Esc);
    app.press(KeyCode::Esc);
    app.drive_lua_tasks();
    assert!(app.actions().iter().any(|action| matches!(action,
        Action::EngineSend(command) if matches!(command.as_ref(), protocol::UiCommand::Cancel))));
    assert!(!sent(&mut app, |command| matches!(
        command,
        protocol::UiCommand::EndNativeSession
    )));
    assert_eq!(app.session.core.native_session, Some(session_id));
}

#[test]
fn native_session_events_for_another_session_are_ignored() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    let end = app.session_history().len();
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionEvent {
        session_id: "other-session".into(),
        event: Box::new(protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
            turn_id: 1,
            delta: protocol::HistoryDelta::new(
                end,
                vec![protocol::HistoryItem::Assistant(
                    protocol::AssistantStep::terminal(
                        Some(protocol::Content::text("STALE_REPLY")),
                        None,
                        Vec::new(),
                    ),
                )],
            ),
        })),
    }));
    assert_eq!(app.session_history().len(), end);
}

#[test]
fn ctrl_c_interrupts_idle_native_background_work_and_keeps_its_session() {
    let mut app = TestApp::builder().build();
    let session_id = native_background_session(&mut app);
    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(app.actions().iter().any(|action| matches!(action,
        Action::EngineSend(command) if matches!(command.as_ref(), protocol::UiCommand::Cancel))));
    assert!(!sent(&mut app, |command| matches!(
        command,
        protocol::UiCommand::EndNativeSession
    )));
    assert_eq!(app.session.core.native_session, Some(session_id));

    app.type_text("fresh prompt");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));
    assert!(
        started_turn(&app),
        "interrupted native work must not block input"
    );
}

#[test]
fn rewinding_ends_the_native_session() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    app.rewind_to_start();
    assert!(sent(&mut app, |command| matches!(
        command,
        protocol::UiCommand::EndNativeSession
    )));
    assert!(app.session.core.native_session.is_none());
}

#[test]
fn history_a_native_session_records_as_its_turn_is_cancelled_is_kept() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("first");
    let turn_id = app.current_turn_id().unwrap();
    let session_id = native_session(&mut app, true, true);
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Cancelled { by: None });
    let appended = |index, text: &str| {
        protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
            turn_id,
            delta: protocol::HistoryDelta::new(
                index,
                vec![protocol::HistoryItem::Assistant(
                    protocol::AssistantStep::terminal(
                        Some(protocol::Content::text(text)),
                        None,
                        Vec::new(),
                    ),
                )],
            ),
        })
    };
    let start = app.session_history().len();
    app.feed_one(SourceEvent::engine(appended(start, "LATE_STEP")));
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionEvent {
        session_id,
        event: Box::new(appended(start + 1, "NEXT_STEP")),
    }));
    let kept = format!("{:?}", &app.session_history()[start..]);
    assert!(
        kept.contains("LATE_STEP") && kept.contains("NEXT_STEP"),
        "{kept}"
    );

    app.rewind_to_start();
    app.wait_for_rewind();
    native_session(&mut app, false, false);
    native_session(&mut app, true, true);
    assert!(app.session.core.native_session.is_some());
    let kept = app.session_history().len();
    app.feed_one(SourceEvent::engine(appended(kept, "STALE_STEP")));
    assert_eq!(app.session_history().len(), kept);
    app.assert_invariants();
}

#[test]
fn reports_from_a_rewound_native_session_do_not_show_work() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    app.rewind_to_start();
    // Claude Code reports its interrupt before it reads the end.
    native_session(&mut app, true, true);
    assert!(app.session.core.native_session.is_none());
    assert_eq!(work_label(&mut app), "");

    native_session(&mut app, false, false);
    native_session(&mut app, true, true);
    assert!(
        app.session.core.native_session.is_some(),
        "the next session reports work again"
    );
    assert_eq!(work_label(&mut app), "working");
}

#[test]
fn rewinding_applies_a_queued_report_that_the_native_session_ended() {
    let mut app = TestApp::builder().build();
    let session_id = native_background_session(&mut app);
    app.inject_engine(EngineEvent::NativeSessionState {
        session_id: session_id.clone(),
        active: false,
        working: false,
    })
    .unwrap();
    app.rewind_to_start();

    native_session(&mut app, true, true);
    assert_eq!(app.session.core.native_session, Some(session_id));
}

#[test]
fn rewinding_applies_queued_reports_that_outlive_the_history() {
    let mut app = TestApp::builder().build();
    native_background_session(&mut app);
    app.feed_one(SourceEvent::engine(native_shell(0, true)));
    assert_eq!(app.session.core.native_processes.len(), 1);
    assert!(app
        .run_session_lua(
            r#"smelt.spawn(function()
            smelt.engine.ask({
                inherit = true,
                messages = { { role = "user", content = "question" } },
            })
            answered = true
        end)"#
        )
        .is_ok());
    app.drive_lua_tasks();
    let asked = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::EngineAsk(ask) => {
                (ask.messages == [user_message("question")]).then_some(ask.id)
            }
            _ => None,
        });
    let id = asked.expect("pending request");
    for event in [
        EngineEvent::NativeProcesses {
            processes: Vec::new(),
        },
        EngineEvent::EngineAskResponse {
            id,
            message: None,
            error: None,
        },
    ] {
        app.inject_engine(event).unwrap();
    }
    app.rewind_to_start();
    app.drive_lua_tasks();

    assert!(app.session.core.native_processes.is_empty());
    assert!(app
        .session
        .eval_lua::<bool>("return answered == true")
        .unwrap());
}

#[test]
fn a_turn_completing_after_a_rewind_does_not_restore_its_history() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("rewound prompt");
    let turn_id = app.current_turn_id().unwrap();
    app.rewind_to_start();
    let rewound = app.session_history().len();
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(
        TurnEvent::TurnComplete {
            turn_id,
            history: Some(protocol::HistoryDelta::new(
                rewound,
                vec![protocol::HistoryItem::user(protocol::Content::text(
                    "rewound prompt",
                ))],
            )),
            meta: None,
        },
    )));
    assert_eq!(app.session_history().len(), rewound);
}

#[test]
fn native_background_work_keeps_the_working_dot_breathing() {
    let mut app = TestApp::builder().build();
    app.animate_with_virtual_clock();
    native_background_session(&mut app);
    assert_eq!(work_label(&mut app), "working");
    let styles: std::collections::HashSet<_> = (0..8)
        .map(|_| {
            let frame = app.advance_animation(200);
            app.working_dot_style(&frame).expect("working dot")
        })
        .collect();
    assert!(
        styles.len() > 1,
        "the dot must animate after the turn: {styles:?}"
    );
}

fn native_shell(started_at_ms: u64, background: bool) -> EngineEvent {
    EngineEvent::NativeProcesses {
        processes: vec![protocol::NativeProcess {
            id: "claude-code:task".into(),
            command: "npm run dev".into(),
            description: None,
            started_at_ms,
            background,
            agent_id: None,
            call_id: Some("call-dev".into()),
            output: "ready\n".into(),
        }],
    }
}

fn sent(app: &mut TestApp, expected: impl Fn(&protocol::UiCommand) -> bool) -> bool {
    app.drive_lua_tasks();
    app.drain_engine_sends().iter().any(expected)
}

/// A native background shell keeps the session waiting but does not block an
/// explicit completion. Its wake clears that, and the wake can complete again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_background_shells_wait_without_blocking_completion() {
    use protocol::event::CONTROL_SOCKET_ENV;
    use smelt_control::door::complete;
    use smelt_control::public_status::PublicState;

    let mut app = TestApp::builder().build();
    app.session.core.session_control.initialize().unwrap();
    let now = protocol::clock::unix_time_ms(app.tui.core.clock.as_ref());
    app.start_turn(1);
    let socket = app.session.core.session_control.agent_env()[CONTROL_SOCKET_ENV].clone();
    let session = native_session(&mut app, true, true);
    app.feed_one(SourceEvent::engine(native_shell(now, true)));
    native_session(&mut app, true, false);
    assert!(app.finish_turn());
    assert_eq!(app.public_status_state_reason().0, PublicState::Waiting);

    app.start_turn(2);
    complete(socket.as_ref(), session.clone(), None)
        .await
        .unwrap();
    assert!(app.finish_turn());
    assert_eq!(app.public_status_state_reason().0, PublicState::Completed);

    native_session(&mut app, true, true);
    assert_eq!(app.public_status_state_reason().0, PublicState::Busy);
    complete(socket.as_ref(), session.clone(), None)
        .await
        .unwrap();
    native_session(&mut app, true, false);
    assert_eq!(app.public_status_state_reason().0, PublicState::Completed);
    assert!(
        complete(socket.as_ref(), session.clone(), None)
            .await
            .is_err(),
        "nothing works once the wake ends"
    );
}

#[test]
fn native_shells_join_the_process_list_and_stop_through_their_agent() {
    let mut app = TestApp::builder().build();
    let session_id = native_background_session(&mut app);
    let now = protocol::clock::unix_time_ms(app.tui.core.clock.as_ref());
    app.feed_one(SourceEvent::engine(native_shell(now - 65_000, true)));
    let (id, command, elapsed, text, running): (String, String, u64, String, bool) = app
        .session
        .eval_lua(
            r#"
            local row = smelt.process.list()[1]
            local out = smelt.process.output(row.id)
            return row.id, row.command, row.elapsed_ms, out.text, out.running
            "#,
        )
        .expect("native shell row");
    assert_eq!(
        (id.as_str(), command.as_str(), text.as_str(), running),
        ("claude-code:task", "npm run dev", "ready\n", true)
    );
    assert!(elapsed >= 65_000);
    assert!(app.render_to_frame().text().contains("1 proc"));
    // Looking at its output asks for the latest.
    assert!(sent(&mut app, |command| matches!(command,
        protocol::UiCommand::ReadNativeProcess { session_id: to, id } if *to == session_id && id == "claude-code:task")));

    // A stop leaves the running list but stays visible in the session view.
    assert!(app.run_lua("smelt.process.stop('claude-code:task')"));
    assert!(sent(&mut app, |command| matches!(command,
        protocol::UiCommand::StopNativeProcess { session_id: to, id, .. } if *to == session_id && id == "claude-code:task")));
    let rows: i64 = app
        .session
        .eval_lua("return #smelt.process.list()")
        .unwrap();
    assert_eq!(rows, 0);
    app.run_session_lua("local row = smelt.process.list({finished = true})[1]; assert(row.running and row.stopping)").unwrap();
    assert!(!app.render_to_frame().text().contains("proc"));
    app.feed_one(SourceEvent::engine(EngineEvent::NativeProcesses {
        processes: Vec::new(),
    }));
    assert!(app
        .session
        .run_lua("assert(not smelt.process.detach_foreground())")
        .is_ok());

    app.feed_one(SourceEvent::engine(native_shell(now, false)));
    assert!(app
        .session
        .run_lua("assert(smelt.process.detach_foreground())")
        .is_ok());
    assert!(sent(&mut app, |command| matches!(command,
        protocol::UiCommand::BackgroundNativeCall { session_id: to, call_id, .. } if *to == session_id && call_id == "call-dev")));
    // It shows in the background at once, so asking again sends nothing.
    assert!(app
        .session
        .run_lua("assert(not smelt.process.detach_foreground())")
        .is_ok());

    // A subagent waits for its own shell; the main agent has nothing to leave.
    let EngineEvent::NativeProcesses { mut processes } = native_shell(now, false) else {
        unreachable!()
    };
    processes[0].agent_id = Some("claude-code:agent".into());
    app.feed_one(SourceEvent::engine(EngineEvent::NativeProcesses {
        processes,
    }));
    assert!(app
        .session
        .run_lua("assert(not smelt.process.detach_foreground())")
        .is_ok());

    app.feed_one(SourceEvent::engine(EngineEvent::NativeProcesses {
        processes: Vec::new(),
    }));
    let rows: i64 = app
        .session
        .eval_lua("return #smelt.process.list()")
        .unwrap();
    assert_eq!(rows, 0);
    assert!(!app.render_to_frame().text().contains("proc"));
}

/// A native turn that runs `calls`, the first of them a foreground command,
/// with a steer waiting for them.
fn steer_waiting_for(calls: &[&str]) -> (TestApp, Vec<protocol::InvocationId>) {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    native_session(&mut app, true, true);
    let invocations = calls
        .iter()
        .map(|call| app.tool_started(*call, "bash", Default::default()))
        .collect();
    app.feed_one(SourceEvent::engine(native_shell(0, false)));
    app.type_text("change of plan");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    app.drain_engine_sends();
    (app, invocations)
}

/// Presses Enter and returns whether it asked to background the command, and
/// whether it interrupted the turn.
fn enter_backgrounds_or_interrupts(app: &mut TestApp) -> (bool, bool) {
    app.press(KeyCode::Enter);
    let sends = app.drain_engine_sends();
    let any = |matches: fn(&protocol::UiCommand) -> bool| sends.iter().any(matches);
    (
        any(|command| matches!(command, protocol::UiCommand::BackgroundNativeCall { .. })),
        any(|command| matches!(command, protocol::UiCommand::Cancel)),
    )
}

#[test]
fn empty_enter_backgrounds_the_command_a_steer_waits_for() {
    let (mut app, invocations) = steer_waiting_for(&["call-dev"]);
    assert_eq!(enter_backgrounds_or_interrupts(&mut app), (true, false));
    // The steer is on its way: while the command moves, once it left the
    // foreground but its call has not returned, and after the call returns.
    assert_eq!(enter_backgrounds_or_interrupts(&mut app), (false, false));
    app.feed_one(SourceEvent::engine(EngineEvent::NativeProcesses {
        processes: Vec::new(),
    }));
    assert_eq!(enter_backgrounds_or_interrupts(&mut app), (false, false));
    app.tool_finished(
        invocations[0],
        "call-dev",
        protocol::ToolOutcome::new("moved".into(), false, None),
        None,
    );
    assert!(app.pending_tool_invocation_ids().is_empty());
    assert_eq!(enter_backgrounds_or_interrupts(&mut app), (false, false));
    assert!(app.agent_running());
}

#[test]
fn empty_enter_interrupts_only_once_no_command_is_left_to_background() {
    let (mut app, _) = steer_waiting_for(&["call-dev", "call-search"]);
    assert_eq!(enter_backgrounds_or_interrupts(&mut app), (true, false));
    assert_eq!(enter_backgrounds_or_interrupts(&mut app), (false, true));
}

#[test]
fn ps_dialog_lists_a_shell_the_agent_starts_while_it_is_open() {
    let mut app = TestApp::builder().build();
    app.animate_with_virtual_clock();
    native_background_session(&mut app);
    app.type_text("/ps");
    app.press(KeyCode::Enter);
    app.feed_one(SourceEvent::LuaWakeup);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("no background processes"), "{frame}");

    let now = protocol::clock::unix_time_ms(app.tui.core.clock.as_ref());
    app.feed_one(SourceEvent::engine(native_shell(now, true)));
    app.wait_until("the shell to show", |app| {
        let frame = app.advance_animation(1000).text();
        frame.contains("npm run dev") && !frame.contains("no background processes")
    });

    app.feed_one(SourceEvent::engine(EngineEvent::NativeProcesses {
        processes: Vec::new(),
    }));
    app.advance_animation(1000);
    app.drive_lua_tasks();
    let frame = app.advance_animation(1000).text();
    assert!(frame.contains("no background processes"), "{frame}");
}

#[test]
fn rewinding_drops_a_reply_claude_code_is_streaming_on_its_own() {
    let mut app = TestApp::builder().build();
    app.animate_with_virtual_clock();
    app.start_submitted_turn("first");
    let first = app.session_history().len() - 1;
    let session_id = native_session(&mut app, true, true);
    assert!(app.finish_turn());
    app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionEvent {
        session_id,
        event: Box::new(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
            delta: "WAKE_REPLY\n\nstill streaming".into(),
        })),
    }));
    for _ in 0..10 {
        app.advance_animation(100);
    }
    assert!(app.render_to_frame().text().contains("WAKE_REPLY"));

    app.rewind_to_history_index(first);
    app.wait_for_rewind();
    app.press_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.start_submitted_turn("again");
    let turn_id = app.current_turn_id().unwrap();
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::TextDelta {
            delta: "AFTER".into(),
        },
    )));
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryAppended {
            turn_id,
            delta: protocol::HistoryDelta::new(
                app.session_history().len(),
                vec![protocol::HistoryItem::Assistant(
                    protocol::AssistantStep::terminal(
                        Some(protocol::Content::text("AFTER")),
                        None,
                        Vec::new(),
                    ),
                )],
            ),
        },
    )));
    assert!(app.finish_turn());
    let frame = app.render_to_frame().text();
    assert!(frame.contains("AFTER"), "{frame}");
    assert!(!frame.contains("WAKE_REPLY"), "{frame}");
    assert!(!frame.contains("still streaming"), "{frame}");
}

fn use_claude_code(app: &mut TestApp) {
    let current = app.session.core.config.available_models[0].clone();
    let mut opus = current.clone();
    opus.key = "claude-code/opus".into();
    opus.provider_name = "claude-code".into();
    opus.model_name = "opus".into();
    opus.provider_type = "claude-code".into();
    opus.api_base = String::new();
    opus.api_key_env = String::new();
    app.set_available_models(vec![current, opus]);
    app.apply_model("claude-code/opus", false);
}

/// The value `/session` shows for how often the context was compacted.
fn shown_compactions(app: &mut TestApp) -> Option<String> {
    app.type_text("/session");
    app.press(KeyCode::Enter);
    let frame = app.render_to_frame().text();
    assert!(frame.contains(" usage ╌"), "{frame}");
    app.press(KeyCode::Esc);
    frame.lines().find_map(|line| {
        let value = line.trim().strip_prefix("compactions")?;
        Some(value.trim().to_owned())
    })
}

#[test]
fn claude_codes_compactions_are_counted_across_resume_and_rewind() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(110, 60);
    use_claude_code(&mut app);
    let compacted = || {
        protocol::HistoryItem::note(protocol::HistoryNote::compaction(Some(27_445), Some(1_192)))
    };
    let user = |text: &str| protocol::HistoryItem::user(protocol::Content::text(text));
    app.session_append_history(user("first"));
    assert_eq!(shown_compactions(&mut app), None);
    for item in [compacted(), user("second"), compacted()] {
        app.session_append_history(item);
    }
    assert_eq!(shown_compactions(&mut app).as_deref(), Some("2"));

    app.show_history();
    app.save_session_and_flush();
    let id = app.session_id();
    assert!(app.resume_session(&id));
    assert!(app
        .conversation_probe()
        .document()
        .history()
        .items()
        .is_empty());
    assert_eq!(shown_compactions(&mut app).as_deref(), Some("2"));

    app.press(KeyCode::F(12));
    let frame = app.render_to_frame().text();
    let row = frame
        .lines()
        .find(|line| line.contains("compaction "))
        .unwrap_or_else(|| panic!("{frame}"));
    assert!(row.contains("2 runs"), "{row}");
    assert!(!row.contains("auto") && !row.contains("manual"), "{row}");
    app.press(KeyCode::F(12));

    app.rewind_to_history(2);
    assert_eq!(shown_compactions(&mut app).as_deref(), Some("1"));
}

fn model_history(
    app: &mut TestApp,
    turn_id: u64,
    identity: protocol::HistoryIdentity,
) -> Result<protocol::ModelHistorySource, String> {
    let (reply, rx) = tokio::sync::oneshot::channel();
    app.dispatch_host_call(engine::HostCall::ModelHistory {
        turn_id,
        identity,
        reply,
    });
    rx.blocking_recv().expect("the host replies")
}

#[test]
fn claude_code_turns_carry_the_history_identity_and_the_host_serves_its_items() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.start_submitted_turn("first");
    assert!(app.finish_turn());
    use_claude_code(&mut app);
    let _ = app.drain_engine_sends();

    app.start_submitted_turn("second");
    let payload = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::StartTurn(payload) => Some(payload),
            _ => None,
        })
        .expect("turn dispatched");
    let protocol::TurnHistory::Identity(identity) = payload.history else {
        panic!("a Claude Code turn carries the history identity");
    };
    let history = app.session_history();
    assert_eq!(identity.len, history.len() - 1);

    let items = model_history(&mut app, payload.turn_id, identity.clone()).unwrap();
    assert_eq!(items.items, history[..identity.len]);
    assert_eq!(protocol::HistoryIdentity::of(&items.items), identity);

    let mut changed = identity.clone();
    changed.extend(&protocol::HistoryItem::user(protocol::Content::text(
        "unseen",
    )));
    changed.len -= 1;
    assert!(model_history(&mut app, payload.turn_id, changed).is_err());
    assert!(model_history(&mut app, payload.turn_id + 1, identity).is_err());
}

fn agent_message(from: &str, body: &str) -> protocol::HistoryItem {
    protocol::HistoryItem::note(protocol::HistoryNote::delivery(
        protocol::DeliveryEvent::AgentMessage { from: from.into() },
        body,
    ))
}

#[cfg(unix)]
#[test]
fn outgoing_peer_messages_show_the_recipient_body_and_delivery_errors() {
    for (output, failed) in [
        ("Message queued for 210bc7fd", false),
        ("Peer not found", true),
    ] {
        let mut app = TestApp::builder()
            .with_init_source("require('smelt.plugins.peers')")
            .build();
        app.set_terminal_size(80, 24);
        app.start_turn(1);
        let id = app.tool_started(
            "send",
            "send_peer_message",
            [
                ("to".into(), serde_json::json!("210bc7fd")),
                ("message".into(), serde_json::json!("hello")),
            ]
            .into(),
        );
        app.tool_finished(
            id,
            "send",
            protocol::ToolOutcome::new(output.into(), failed, None),
            Some(1),
        );
        let screen = app.render_to_frame().text();
        assert!(screen.contains("→ 210bc7fd"), "{screen}");
        assert!(screen.contains("hello"), "{screen}");
        assert_eq!(screen.contains(output), failed, "{screen}");
    }
}

#[test]
fn an_agent_message_shows_its_sender_and_body() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("hi")));
    app.session_append_history(agent_message("worker", "Tests pass on **main**."));
    app.show_history();
    app.render_silent();
    let screen = app.presented_frame().text();
    assert!(screen.contains("← worker"), "{screen}");
    assert!(screen.contains("Tests pass on main."), "{screen}");
}

#[test]
fn agent_messages_that_arrive_together_group_by_sender() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("hi")));
    app.session_append_history(agent_message("worker", "first"));
    app.session_append_history(agent_message("worker", "second"));
    app.session_append_history(protocol::HistoryItem::note(
        protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::AgentEnded {
                agent_id: "claude-code:a1".into(),
                title: "Review".into(),
                status: protocol::AgentStatus::Completed,
                ended_at_ms: None,
            },
            "No issues found",
        ),
    ));
    app.show_history();
    app.render_silent();
    let screen = app.presented_frame().text();
    assert!(
        screen.contains("agent messages: 3 from worker, Review"),
        "{screen}"
    );
    assert!(!screen.contains("No issues found"), "{screen}");
}

#[test]
fn the_statusline_counts_running_agents() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(100, 30);
    observed(&mut app, protocol::AgentStatus::Running);
    app.render_silent();
    assert!(app.presented_frame().text().contains("1 agent"));
    observed(&mut app, protocol::AgentStatus::Completed);
    app.render_silent();
    assert!(!app.presented_frame().text().contains("1 agent"));
}

#[test]
fn notes_the_native_session_holds_wait_dimmed_in_the_order_they_join() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(90, 24);
    app.start_turn(7);
    let process = protocol::HistoryNote::delivery(
        protocol::DeliveryEvent::process_ended(
            "claude-code:shell",
            Some(0),
            protocol::JobTermination::Exited,
        ),
        "",
    );
    let message = protocol::HistoryNote::delivery(
        protocol::DeliveryEvent::AgentMessage {
            from: "worker".into(),
        },
        "Tests pass.",
    );
    app.feed_one(SourceEvent::engine(EngineEvent::NativeHeldNotes {
        notes: vec![process.clone(), message.clone()],
    }));
    let frame = app.render_to_frame();
    let (process_col, process_row) = app
        .screen_position("background process claude-code:shell finished")
        .unwrap_or_else(|| panic!("{}", frame.text()));
    let (message_col, message_row) = app
        .screen_position("← worker")
        .unwrap_or_else(|| panic!("{}", frame.text()));
    // Pending blocks keep the gap they will have once they join.
    assert_eq!(message_row, process_row + 2, "{}", frame.text());
    assert!(frame.styles[process_row as usize][process_col as usize].dim);
    assert!(frame.styles[message_row as usize][message_col as usize].dim);

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryAppended {
            turn_id: 7,
            delta: protocol::HistoryDelta::new(
                app.session_snapshot().history.len(),
                vec![
                    protocol::HistoryItem::note(process),
                    protocol::HistoryItem::note(message),
                ],
            ),
        },
    )));
    let frame = app.render_to_frame();
    assert_eq!(
        frame.text().matches("← worker").count(),
        1,
        "the message joined once: {}",
        frame.text()
    );
    let (col, row) = app
        .screen_position("← worker")
        .unwrap_or_else(|| panic!("{}", frame.text()));
    assert!(!frame.styles[row as usize][col as usize].dim);
}

fn agent_event(app: &mut TestApp, parent: &str, id: &str, event: EngineEvent) {
    app.feed_one(SourceEvent::engine(EngineEvent::AgentOutput {
        session_id: parent.into(),
        agent_id: id.into(),
        generation: 1,
        event: Box::new(event),
    }));
}

fn said(text: &str) -> Vec<protocol::HistoryItem> {
    vec![protocol::HistoryItem::Assistant(
        protocol::AssistantStep::terminal(Some(protocol::Content::text(text)), None, Vec::new()),
    )]
}

fn agent_says(app: &mut TestApp, parent: &str, id: &str, index: usize, text: &str) {
    agent_event(
        app,
        parent,
        id,
        protocol::EngineEvent::Turn(TurnEvent::HistoryAppended {
            turn_id: 0,
            delta: protocol::HistoryDelta::new(index, said(text)),
        }),
    );
}

/// Opens the viewer over two running agents, Alpha and Beta.
fn viewer_over_two_agents(app: &mut TestApp) -> String {
    let parent = two_running_agents(app);
    open_viewer(app);
    parent
}

fn open_viewer(app: &mut TestApp) {
    app.run_lua_result("require('smelt.plugins.subagents').open()")
        .unwrap();
    app.drive_lua_tasks();
}

/// Two running agents, Alpha and Beta, that have each said something.
fn two_running_agents(app: &mut TestApp) -> String {
    app.animate_with_virtual_clock();
    app.set_terminal_size(110, 30);
    let parent = app.session_snapshot().id;
    for (id, title) in [("a", "Alpha"), ("b", "Beta")] {
        app.feed_one(SourceEvent::engine(agent(
            &parent,
            id,
            None,
            title,
            protocol::AgentStatus::Running,
        )));
    }
    agent_says(app, &parent, "a", 0, "ALPHA_TEXT");
    agent_says(app, &parent, "b", 0, "BETA_TEXT");
    parent
}

fn click(app: &mut TestApp, text: &str) {
    use crossterm::event::{MouseButton, MouseEventKind};
    let at = app
        .screen_position(text)
        .unwrap_or_else(|| panic!("{text} on screen"));
    app.mouse(MouseEventKind::Down(MouseButton::Left), at);
    app.mouse(MouseEventKind::Up(MouseButton::Left), at);
    app.drive_lua_tasks();
}

fn viewer_visible(app: &mut TestApp) -> bool {
    app.render_to_frame().text().contains("─ subagents ─")
}

#[test]
fn agent_viewer_composes_the_live_preview_beside_the_list() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local ui = smelt.ui
        ui.configure('subagents', {width = 90})
        ui.source('subagents', 'root', function(ctx)
            return ui.hbox({{ctx.parts.list, width = 32}, {ctx.parts.preview, width = 'fill'}})
        end)
    "#,
    )
    .unwrap();
    viewer_over_two_agents(&mut app);
    let (x, _) = app.screen_position("ALPHA_TEXT").unwrap();
    assert!(x >= 42, "{}", app.render_to_frame().text());
    let probe = app.ui_probe();
    let rect = probe
        .win(probe.focus().unwrap())
        .unwrap()
        .viewport
        .unwrap()
        .rect;
    assert_eq!((rect.x, rect.width), (10, 32));
    app.press(KeyCode::Char('j'));
    assert!(app.render_to_frame().text().contains("BETA_TEXT"));
    app.press(KeyCode::Esc);
    app.assert_invariants();
}

#[test]
fn clicking_a_run_shows_its_transcript_and_clicking_the_transcript_focuses_it() {
    let mut app = TestApp::builder().build();
    viewer_over_two_agents(&mut app);
    assert!(app.render_to_frame().text().contains("ALPHA_TEXT"));

    click(&mut app, "Beta");
    let frame = app.render_to_frame().text();
    assert!(frame.contains("BETA_TEXT"), "{frame}");
    assert!(!frame.contains("ALPHA_TEXT"), "{frame}");

    let runs = app.ui_probe().focus();
    click(&mut app, "BETA_TEXT");
    assert_ne!(app.ui_probe().focus(), runs);
    // Tab returns to the run list from a clicked transcript.
    app.press(KeyCode::Tab);
    assert_eq!(app.ui_probe().focus(), runs);
}

#[test]
fn the_viewer_stays_closed_however_it_closes() {
    let close_with: [fn(&mut TestApp); 3] = [
        |app| app.press(KeyCode::Esc),
        |app| assert!(app.tui.close_active_modal()),
        // Ctrl+C in a run's transcript closes the whole viewer.
        |app| {
            app.press(KeyCode::Enter);
            app.drive_lua_tasks();
            app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
        },
    ];
    for (case, close) in close_with.into_iter().enumerate() {
        let mut app = TestApp::builder().build();
        let parent = two_running_agents(&mut app);
        let windows = app.ui_probe().iter_wins().count();
        open_viewer(&mut app);
        close(&mut app);
        app.drive_lua_tasks();
        assert!(!viewer_visible(&mut app));

        app.feed_one(SourceEvent::engine(agent(
            &parent,
            "a",
            None,
            "Alpha",
            protocol::AgentStatus::Completed,
        )));
        agent_says(&mut app, &parent, "b", 1, "MORE");
        app.advance_animation(300);
        assert!(!viewer_visible(&mut app));
        assert!(app.state().focused_overlay.is_none(), "case {case}");
        assert_eq!(
            app.ui_probe().iter_wins().count(),
            windows,
            "case {case}: viewer windows remain"
        );
    }
}

#[test]
fn a_permission_prompt_waits_for_the_viewer_to_close() {
    let mut app = TestApp::builder().build();
    viewer_over_two_agents(&mut app);
    app.start_submitted_turn("delegate");
    app.feed_one(SourceEvent::engine(EngineEvent::RequestPermission {
        invocation_id: protocol::InvocationId::new(7),
        request_id: 7,
        call_id: "call-7".into(),
        tool_name: "ToolSearch".into(),
        provider: Some("claude-code".into()),
        native: Some(protocol::NativeTool {
            origin: "claude-code".into(),
            name: "ToolSearch".into(),
        }),
        args: std::collections::HashMap::from([("query".into(), serde_json::json!("x"))]),
        called_at_ms: 0,
        summary: protocol::StyledLines::from_plain("x"),
        access: protocol::Access::Write,
    }));
    app.drive_lua_tasks();
    app.tui.open_deferred_dialogs();
    let frame = app.render_to_frame().text();
    assert!(frame.contains("─ subagents ─"), "{frame}");
    assert!(!frame.contains("claude-code/ToolSearch: x"), "{frame}");

    app.press(KeyCode::Esc);
    app.tui.open_deferred_dialogs();
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    assert!(!frame.contains("─ subagents ─"), "{frame}");
    assert!(frame.contains("claude-code/ToolSearch: x"), "{frame}");
}

#[test]
fn background_agent_approvals_open_one_at_a_time_and_outlive_the_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    let session_id = native_session(&mut app, true, true);
    let native = |app: &mut TestApp, event| {
        app.feed_one(SourceEvent::engine(EngineEvent::NativeSessionEvent {
            session_id: session_id.clone(),
            event: Box::new(event),
        }));
    };
    for id in [7, 8, 9] {
        let query = format!("query-{id}");
        native(
            &mut app,
            EngineEvent::RequestPermission {
                invocation_id: protocol::InvocationId::new(id),
                request_id: id,
                call_id: format!("call-{id}"),
                tool_name: "ToolSearch".into(),
                provider: Some("claude-code".into()),
                native: Some(protocol::NativeTool {
                    origin: "claude-code".into(),
                    name: "ToolSearch".into(),
                }),
                args: std::collections::HashMap::from([("query".into(), query.clone().into())]),
                called_at_ms: 0,
                summary: protocol::StyledLines::from_plain(query),
                access: protocol::Access::Write,
            },
        );
    }
    assert_eq!(app.open_confirm_count(), 1);
    assert_eq!(app.pending_deferred_dialog_count(), 2);

    assert!(app.finish_turn());
    // Claude Code withdraws the second request before the user reaches it.
    native(
        &mut app,
        EngineEvent::ToolExecutionCancelled {
            turn_id: 1,
            invocation_id: protocol::InvocationId::new(8),
        },
    );
    assert_eq!(app.pending_deferred_dialog_count(), 1);
    app.clear_actions();
    for query in ["query-7", "query-9"] {
        let frame = app.render_to_frame().text();
        assert!(
            frame.contains(&format!("claude-code/ToolSearch: {query}")),
            "{frame}"
        );
        app.pass_dialog_key_guard();
        app.press(KeyCode::Enter);
    }
    let decisions: Vec<_> = app
        .actions()
        .iter()
        .filter_map(|action| match action {
            Action::EngineSend(command) => match command.as_ref() {
                protocol::UiCommand::PermissionDecision {
                    request_id,
                    approved,
                    ..
                } => Some((*request_id, *approved)),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(decisions, [(7, true), (9, true)]);
    assert!(app.state().active_modal.is_none());
    app.assert_invariants();
}

#[test]
fn a_running_agent_shows_the_tool_calls_it_makes() {
    let mut app = TestApp::builder().build();
    app.animate_with_virtual_clock();
    app.set_terminal_size(110, 30);
    app.start_turn(1);
    let parent = app.session_snapshot().id;
    let started = |id: u64, name: &str, args: serde_json::Value| {
        EngineEvent::Turn(TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(id),
            call_id: format!("call-{id}"),
            tool_name: name.into(),
            args: serde_json::from_value(args).unwrap(),
            called_at_ms: 0,
        })
    };
    app.feed_one(SourceEvent::engine(started(
        1,
        "claude-code/Agent",
        serde_json::json!({"description": "Fix the build", "prompt": "Fix it"}),
    )));
    let mut update = agent(
        &parent,
        "a",
        None,
        "Fix the build",
        protocol::AgentStatus::Running,
    );
    if let EngineEvent::AgentUpdated { agent, .. } = &mut update {
        agent.call_id = Some("call-1".into());
    }
    app.feed_one(SourceEvent::engine(update));
    let commands = ["cargo check", "cargo build", "cargo test"];
    for (id, command) in (2..).zip(commands) {
        agent_event(
            &mut app,
            &parent,
            "a",
            started(id, "bash", serde_json::json!({ "command": command })),
        );
        let frame = app.advance_animation(1000).text();
        let rows: Vec<_> = frame.lines().map(str::trim).collect();
        let header = rows
            .iter()
            .position(|row| row.contains("claude-code/Agent Fix the build"))
            .unwrap_or_else(|| panic!("{frame}"));
        assert_eq!(rows[header + 1], format!("bash {command}"), "{frame}");
        assert_eq!(rows[header + 2], "", "{frame}");
    }

    app.run_lua_result("smelt.transcript.fold({ kind = 'tool' }, 'open')")
        .unwrap();
    let frame = app.advance_animation(1000).text();
    for command in commands {
        assert!(frame.contains(&format!("  bash {command}")), "{frame}");
    }

    app.run_lua_result("require('smelt.plugins.subagents').open()")
        .unwrap();
    app.drive_lua_tasks();
    let frame = app.render_to_frame().text();
    let row = frame.lines().find(|row| row.contains('●')).unwrap();
    assert!(row.contains("Fix the build"), "{frame}");
    assert!(row.contains("bash cargo test"), "{frame}");
    assert!(row.trim_end().ends_with("4s"), "{frame}");
}

#[test]
fn reopening_the_viewer_starts_at_the_run_list() {
    let mut app = TestApp::builder().build();
    viewer_over_two_agents(&mut app);
    app.press(KeyCode::Enter);
    assert!(!viewer_visible(&mut app), "the transcript fills the viewer");
    app.press_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    app.drive_lua_tasks();

    app.run_lua_result("require('smelt.plugins.subagents').open()")
        .unwrap();
    app.drive_lua_tasks();
    assert!(viewer_visible(&mut app));
    app.press(KeyCode::Char('j'));
    assert!(app.render_to_frame().text().contains("BETA_TEXT"));
}

#[test]
fn the_transcript_shows_the_task_running_tools_and_steered_messages() {
    let mut app = TestApp::builder().build();
    let parent = viewer_over_two_agents(&mut app);
    agent_event(
        &mut app,
        &parent,
        "a",
        protocol::EngineEvent::Turn(TurnEvent::Steered {
            turn_id: 0,
            ids: Vec::new(),
            delta: protocol::HistoryDelta::new(
                1,
                vec![protocol::HistoryItem::user(protocol::Content::text(
                    "STEERED_TEXT",
                ))],
            ),
        }),
    );
    agent_says(&mut app, &parent, "a", 2, "AFTER_STEER");
    agent_event(
        &mut app,
        &parent,
        "a",
        protocol::EngineEvent::Turn(TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(41),
            call_id: "call-41".into(),
            tool_name: "bash".into(),
            args: std::collections::HashMap::from([(
                "command".into(),
                serde_json::json!("sleep 4; echo LIVE_COMMAND"),
            )]),
            called_at_ms: 0,
        }),
    );
    app.advance_animation(300);
    let frame = app.render_to_frame().text();
    for text in [
        "Review",
        "ALPHA_TEXT",
        "STEERED_TEXT",
        "AFTER_STEER",
        "LIVE_COMMAND",
    ] {
        assert!(frame.contains(text), "{text} missing:\n{frame}");
    }
}

#[test]
fn the_viewer_shows_sessions_that_this_one_started_and_their_newest_output() {
    let guard = test_home_guard();
    let mut app = TestApp::builder().build_with_test_home_guard(&guard);
    app.set_terminal_size(110, 30);
    let sessions = smelt_session::SessionStorage::in_state_dir();
    let mut worker = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
    worker.title = Some("My worker".into());
    worker.started_by = Some(app.session.conversation.id().to_owned());
    let mut say = |text: &str| {
        let content = protocol::Content::text(text);
        worker.history.push(protocol::HistoryItem::user(content));
        worker.updated_at_ms += 1;
        sessions.save(&worker).unwrap();
        worker.id.clone()
    };
    let id = say("first report");
    app.run_lua_result(&format!(
        r#"
        state, stopped = 'running', 0
        smelt.sessions.live = function()
            return {{ {{ id = '{id}', started_by = smelt.session.id(), created_at_ms = 0, since_ms = 0 }} }}
        end
        smelt.sessions.get = function(id)
            assert(id == '{id}')
            return {{
                submissions = function() return {{ {{ submission = 'job', state = state }} }} end,
                receipt = function(_, job)
                    assert(job == 'job')
                    return {{
                        state = function() return {{ state = state }} end,
                        cancel = function() state, stopped = 'withdrawn', stopped + 1; return true end,
                    }}
                end,
            }}
        end
        require('smelt.plugins.subagents').open()
        "#
    ))
    .unwrap();
    // The viewer reads the sessions in the background and draws them later.
    let wait_for = |app: &mut TestApp, needle: &str| {
        let deadline = smelt_test_support::wait::deadline();
        loop {
            app.feed_one(SourceEvent::Tick(300));
            app.tick_timers();
            app.settle_lua();
            let frame = app.render_to_frame().text();
            if frame.contains(needle) {
                return frame;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "missing {needle}:\n{frame}"
            );
        }
    };
    let frame = wait_for(&mut app, "first report");
    assert!(frame.contains("My worker"), "{frame}");
    assert!(frame.contains("1 running"), "{frame}");
    assert!(frame.contains("ctrl+x stop"), "{frame}");

    say("second report");
    wait_for(&mut app, "second report");

    app.type_text("dd");
    let frame = wait_for(&mut app, "stopped");
    assert_eq!(app.lua_int_global("stopped"), Some(1));
    assert!(!frame.contains("ctrl+x stop"), "{frame}");
}
