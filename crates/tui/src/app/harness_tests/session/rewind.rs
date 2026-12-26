use super::history::*;
use super::*;
use smelt_harness::session::rewind::{RewindTurn, REWIND_PAGE_SIZE};

#[test]
fn live_rewind_page_visits_only_indexed_users() {
    let mut app = TestApp::builder().build();
    let mut history = vec![user(&"α".repeat(4_096))];
    history.extend((0..16_384).map(|_| assistant("tool and assistant history")));
    history.push(user("last user"));
    app.session.conversation.replace_history(history);
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let request = app.session.rewind_page_request(None);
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

#[test]
fn full_live_rewind_page_does_not_read_the_stored_prefix() {
    let mut app = large_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.ensure_writer_ready();
    for index in 0..=REWIND_PAGE_SIZE {
        app.session_append_history(user(&format!("live user {index}")));
        app.session_append_history(assistant("live assistant"));
    }
    let request = app.session.rewind_page_request(None);
    assert!(!request.needs_storage());
    let page = request.read().unwrap();
    assert_eq!(page.turns.len(), REWIND_PAGE_SIZE);
    assert_eq!(page.turns[0].label, "live user 1");
    assert_eq!(page.next_before, Some(130));
    let request = app.session.rewind_page_request(Some(0));
    assert!(!request.needs_storage());
    assert!(request.read().unwrap().turns.is_empty());
}

#[test]
fn stalled_rewind_keeps_spinner_and_debug_panels_responsive() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    // The harness freezes animation for snapshots. Animate against the virtual
    // wall clock for this frame-progress assertion.
    app.animate_with_virtual_clock();
    let held = app.session.hold_next_rewind_read();
    app.run_prompt_command("/rewind");
    app.wait_for_lua_dialog();
    app.press(crossterm::event::KeyCode::Up);
    app.press(crossterm::event::KeyCode::Enter);
    app.drive_lua_tasks();
    assert!(app.session.rewind_is_pending());
    let mut dots = std::collections::HashSet::new();
    let mut last_frame = String::new();
    for _ in 0..8 {
        let rendered = app.advance_animation(150);
        let frame = rendered.text();
        let dot = app
            .working_dot_style(&rendered)
            .expect("styled working dot");
        assert!(frame.contains('●'), "{frame}");
        dots.insert(dot);
        last_frame = frame;
    }
    assert!(last_frame.contains("preparing rewind"), "{last_frame}");
    assert!(
        dots.len() >= 4,
        "the coal must keep breathing while preparation waits"
    );
    for key in [
        crossterm::event::KeyCode::F(12),
        crossterm::event::KeyCode::Tab,
    ] {
        app.press(key);
        assert!(app
            .render_unsettled_silent()
            .text()
            .contains("─ inspector  session  timing"));
    }
    app.press(crossterm::event::KeyCode::F(12));
    assert!(app.session.rewind_is_pending());
    assert_eq!(app.prompt_source(), "");
    drop(held);
    app.wait_for_rewind();
    assert_eq!(app.prompt_source(), "old user 126");
}

#[test]
fn live_rewind_with_stored_dependencies_prepares_off_ui() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.session.stage_request_history_item(
        user("live user"),
        Some(Block::User {
            text: "live user".into(),
            image_labels: vec![],
            command: false,
            sent_at_ms: None,
        }),
    );
    app.run_prompt_command("/rewind");
    app.wait_for_lua_dialog();
    app.press(crossterm::event::KeyCode::Up);
    app.press(crossterm::event::KeyCode::Enter);
    app.drive_lua_tasks();
    assert_eq!(
        app.prompt_source(),
        "",
        "stored dependencies must prepare off UI"
    );
    assert!(app.session.rewind_is_pending());
    app.wait_for_rewind();
    assert_eq!(app.prompt_source(), "live user");
    assert_eq!(app.session_message_count(), 128);
}

#[test]
fn stored_rewind_installs_prepared_counts_without_ui_history_reads() {
    let mut app = large_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.ensure_writer_ready();
    let prepared = app.session.read_stored_rewind(64);
    assert_eq!(prepared.user_turn_count, 32);
    let enabled = smelt_perf::perf::enabled();
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let input = app.session.apply_stored_rewind(prepared);
    assert_eq!(input.text(), "old user 64");
    for _ in 0..8 {
        assert_eq!(
            app.session
                .eval_lua::<usize>("return smelt.session.info().turn_count")
                .unwrap(),
            32
        );
    }
    let opens = smelt_perf::perf::snapshot()
        .duration("session:history:open_store")
        .count;
    smelt_perf::perf::set_enabled(enabled);
    assert_eq!(opens, 0);
    app.save_session_and_flush();
    assert_eq!(
        app.session
            .eval_lua::<usize>("return smelt.session.info().turn_count")
            .unwrap(),
        32
    );
    assert!(app.resume_session(&id));
    assert_eq!(
        app.session
            .eval_lua::<usize>("return smelt.session.info().turn_count")
            .unwrap(),
        32
    );
}

#[test]
fn rewind_before_checkpoint_preserves_stored_model_context() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.ensure_writer_ready();
    let prepared = app.session.read_stored_rewind(64);
    app.session.apply_stored_rewind(prepared);
    let read = app.session.conversation.document().model_history_read();
    assert!(read.needs_storage(smelt_session::history::TurnHistoryForm::Items));
    let identity = read.identity().unwrap();
    let history = read.read().unwrap().items;
    assert_eq!(history.len(), 64);
    assert_eq!(identity, protocol::HistoryIdentity::of(&history));
    assert_eq!(history[0], user("old user 0"));
    assert_eq!(
        app.session.conversation.document().history().items().len(),
        0
    );
}

#[test]
fn failed_stored_count_preparation_leaves_history_and_navigation_unchanged() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.ensure_writer_ready();
    let mut missing = app.session.conversation.open().store_address().unwrap();
    missing.session_id = "0".repeat(64);
    app.session
        .conversation
        .document_mut()
        .set_history_for_test(smelt_session::history::SessionHistory::stored(
            missing,
            128,
            64,
            [],
        ));
    assert!(app.session.session_truncate_from(64).is_err());
    assert_eq!(app.session_message_count(), 128);
    assert_eq!(
        app.eval_lua::<usize>("return smelt.session.info().turn_count")
            .unwrap(),
        64
    );
}

#[test]
fn rewind_pages_preserve_history_coordinates_without_decoding_assistant_output() {
    const HISTORY_LEN: usize = 1_024;
    let mut app = large_saved_session_app(HISTORY_LEN);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.session_append_history(user("live user"));
    app.ensure_writer_ready();
    smelt_perf::perf::clear();
    smelt_perf::perf::set_enabled(true);
    let mut before = None;
    let mut indices = Vec::new();
    loop {
        let page = app.session.rewind_page_request(before).read().unwrap();
        assert!(page.turns.len() <= REWIND_PAGE_SIZE);
        assert!(page
            .turns
            .windows(2)
            .all(|pair| pair[0].history_idx < pair[1].history_idx));
        if before.is_none() {
            assert_eq!(page.turns.last().unwrap().label, "live user");
            assert_eq!(page.turns.last().unwrap().history_idx, HISTORY_LEN);
        }
        indices.extend(page.turns.iter().rev().map(|turn| turn.history_idx));
        match page.next_before {
            Some(cursor) => {
                assert!(before.is_none_or(|previous| cursor < previous));
                before = Some(cursor);
            }
            None => break,
        }
    }
    smelt_perf::perf::set_enabled(false);
    let snapshot = smelt_perf::perf::snapshot();
    assert_eq!(snapshot.value("store:history:decoded_rows").count, 0);
    assert_eq!(
        indices,
        (0..=HISTORY_LEN)
            .rev()
            .filter(|index| index % 2 == 0)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        app.session.conversation.document().history().items().len(),
        1
    );
}

#[test]
fn resumed_session_keeps_every_user_turn_rewindable() {
    const HISTORY_LEN: usize = 1_024;
    let mut app = large_saved_session_app(HISTORY_LEN);
    let id = app.session_id();

    assert!(app.resume_session(&id));
    assert!(app.session.conversation.document().is_stored());
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .is_empty());

    let turns = app.session.rewind_turns().unwrap();
    assert_eq!(turns.len(), HISTORY_LEN / 2);
    assert_eq!(
        turns.first(),
        Some(&RewindTurn {
            history_idx: 0,
            label: "old user 0".into(),
        })
    );
    assert_eq!(turns.last().map(|turn| turn.history_idx), Some(1_022));

    app.rewind_to_history_index(0);
    app.wait_for_rewind();
    assert_eq!(app.prompt_source(), "old user 0");
    app.flush_persist();

    let snapshot = session_reader(&app, &id)
        .state()
        .expect("read rewound session");
    assert_eq!(snapshot.head.history_len.get(), 0);
    assert_eq!(snapshot.head.transcript_record_count.get(), 0);

    assert!(app.resume_session(&id));
    assert_eq!(app.session_message_count(), 0);
    assert!(app.model_history().is_empty());
    assert!(app.session.rewind_turns().unwrap().is_empty());
}

#[test]
fn stored_rewind_selection_keeps_input_responsive_and_a_new_draft() {
    let mut app = compacted_saved_session_app(128);
    let session_id = app.session_id();
    assert!(app.resume_session(&session_id));
    app.run_prompt_command("/rewind");
    app.wait_for_lua_dialog();
    app.press(crossterm::event::KeyCode::Up);
    app.press(crossterm::event::KeyCode::Enter);
    app.drive_lua_tasks();
    assert!(app.state().active_modal.is_none());
    assert_eq!(app.prompt_source(), "", "stored rewind must prepare off UI");
    app.type_text("new draft");
    assert_eq!(app.prompt_source(), "new draft");
    app.wait_for_rewind();
    assert_eq!(app.prompt_source(), "old user 126\nnew draft");
    assert_eq!(app.session_message_count(), 126);
    assert!(!app.session.core.busy.is_busy());
}

#[test]
fn stored_rewind_reads_once_record_shifts_are_durable() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.ensure_writer_ready();
    let release = app.pause_persistence();
    let records = app.session.conversation.records().history().record_count();
    app.session.truncate_transcript_records(records - 1);
    app.save_session();
    assert_eq!(
        app.session.conversation.records().history().stored_layout(),
        None
    );

    app.rewind_to_history_index(50);
    assert!(app.session.rewind_is_settling());
    app.session.drain_persist_reports();
    assert!(app.session.rewind_is_settling());

    release.send(()).unwrap();
    app.wait_for_rewind();
    assert_eq!(app.session_message_count(), 50);
    assert_eq!(app.prompt_source(), "old user 50");
    assert!(!app.session.core.busy.is_busy());
}

fn take_rewind_result(app: &mut TestApp) -> Event {
    let deadline = smelt_test_support::wait::deadline();
    loop {
        if let Some(event) = app.session.take_event() {
            match event {
                Event::RewindPrepared(_) => return event,
                event => app.session.handle_event(event),
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rewind worker timed out"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn double_escape_cancels_stored_rewind_without_applying_a_late_result() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.rewind_to_history_index(100);
    let result = take_rewind_result(&mut app);
    app.press(crossterm::event::KeyCode::Esc);
    app.press(crossterm::event::KeyCode::Esc);
    app.drive_lua_tasks();
    assert!(!app.session.rewind_is_pending());
    app.session.handle_event(result);
    assert_eq!(app.session_message_count(), 128);
    assert_eq!(app.prompt_source(), "");
    assert!(!app.session.core.busy.is_busy());
}

#[test]
fn stored_rewind_result_cannot_replace_a_newer_selection() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.rewind_to_history_index(100);
    let result = take_rewind_result(&mut app);
    app.rewind_to_history_index(50);
    app.session.handle_event(result);
    assert!(app.session.rewind_is_pending());
    assert_eq!(app.session_message_count(), 128);
    app.wait_for_rewind();
    assert_eq!(app.session_message_count(), 50);
    assert_eq!(app.prompt_source(), "old user 50");
    assert!(!app.session.core.busy.is_busy());
}

#[test]
fn session_replacement_rejects_a_late_stored_rewind_result() {
    let mut app = compacted_saved_session_app(128);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    app.rewind_to_history_index(100);
    let result = take_rewind_result(&mut app);
    app.run_prompt_command("/clear");
    assert_ne!(app.session.conversation.id(), id);
    app.session.handle_event(result);
    assert_eq!(app.session_message_count(), 0);
    assert_eq!(app.prompt_source(), "");
    assert!(!app.session.core.busy.is_busy());
}

#[test]
fn a_second_rewind_goes_back_from_the_first_one() {
    const HISTORY_LEN: usize = 128;
    const TARGET_HISTORY_INDEX: usize = 100;
    const PREVIOUS_USER_INDEX: usize = TARGET_HISTORY_INDEX - 2;
    let mut app = large_saved_session_app(HISTORY_LEN);
    let session_id = app.session_id();

    assert!(app.resume_session(&session_id));
    app.run_prompt_command("/rewind");
    app.wait_for_lua_dialog();
    assert!(app.state().active_modal.is_some());
    for _ in 0..HISTORY_LEN / 2 - TARGET_HISTORY_INDEX / 2 {
        app.press(crossterm::event::KeyCode::Up);
    }
    app.press(crossterm::event::KeyCode::Enter);
    app.drive_lua_tasks();
    app.wait_for_rewind();
    assert_eq!(
        app.prompt_source(),
        format!("old user {TARGET_HISTORY_INDEX}")
    );
    let retained_origins = {
        let transcript = app.tui.transcript.history();
        transcript
            .blocks()
            .iter()
            .filter_map(|id| transcript.block_origin(*id))
            .collect::<Vec<_>>()
    };
    assert!(!retained_origins.is_empty());
    assert!(retained_origins.iter().all(|origin| {
        !matches!(origin, smelt_core::BlockOrigin::History(index) if *index >= TARGET_HISTORY_INDEX)
    }));
    app.flush_persist();
    let rewound = session_reader(&app, &session_id)
        .state()
        .expect("read first rewind");
    assert_eq!(
        rewound.head.history_len.get() as usize,
        TARGET_HISTORY_INDEX
    );
    assert_eq!(
        rewound.head.transcript_record_count.get() as usize,
        TARGET_HISTORY_INDEX
    );

    app.run_prompt_command("/rewind");
    app.wait_for_lua_dialog();
    assert!(app.state().active_modal.is_some());
    app.press(crossterm::event::KeyCode::Up);
    app.press(crossterm::event::KeyCode::Enter);
    app.drive_lua_tasks();
    app.wait_for_rewind();

    assert_eq!(
        app.prompt_source(),
        format!("old user {PREVIOUS_USER_INDEX}\nold user {TARGET_HISTORY_INDEX}"),
        "the second rewind keeps the first rewound prompt below"
    );
    assert!(
        app.toast().is_none(),
        "repeated rewind should not report an error: {:?}",
        app.toast()
    );
}

#[test]
fn rewind_turn_enumeration_reports_store_failure_without_partial_results() {
    let mut app = compacted_saved_session_app(1_024);
    let id = app.session_id();
    assert!(app.resume_session(&id));
    std::fs::remove_file(app.session.core.sessions.store().database_path())
        .expect("remove session database");

    app.run_lua_result(
        r#"
        smelt.spawn(function()
            local page, err = smelt.session.rewind_points()
            turns_read = { page == nil, err or "" }
        end)
        "#,
    )
    .unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while app
        .eval_lua::<Option<mlua::Table>>("return turns_read")
        .unwrap()
        .is_none()
    {
        app.advance_lua(deadline, "turn enumeration");
    }
    let (no_page, error): (bool, String) =
        app.eval_lua("return turns_read[1], turns_read[2]").unwrap();

    assert!(no_page, "turn enumeration must fail as one operation");
    assert!(error.contains("open rewind index"), "{error}");
}

#[test]
fn resumed_rewind_persists_replacement_history_and_transcript_suffix() {
    const HISTORY_LEN: usize = 1_024;
    const INITIAL_HISTORY_INDEX: usize = 100;
    const TARGET_HISTORY_INDEX: usize = 98;
    let mut app = large_saved_session_app(HISTORY_LEN);
    let id = app.session_id();
    let expected_record_prefix = stored_transcript(&session_reader(&app, &id))
        .into_iter()
        .take(TARGET_HISTORY_INDEX)
        .collect::<Vec<_>>();

    assert!(app.resume_session(&id));
    assert!(app
        .session
        .conversation
        .document()
        .history()
        .items()
        .is_empty());
    assert_eq!(
        app.rewind_to_history(INITIAL_HISTORY_INDEX),
        Some(("old user 100".into(), Vec::new()))
    );
    assert!(app.tui.transcript.history().blocks().iter().any(|id| {
        app.tui.transcript.history().block_origin(*id)
            == Some(smelt_core::BlockOrigin::History(TARGET_HISTORY_INDEX))
    }));
    assert_eq!(
        app.rewind_to_history(TARGET_HISTORY_INDEX),
        Some(("old user 98".into(), Vec::new()))
    );

    let replacement_user_idx = app.session.conversation.commit_request_history_item(
        user("replacement user"),
        Some(Block::User {
            text: "replacement user".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        }),
    );
    let replacement_assistant_idx = app.session.conversation.commit_request_history_item(
        assistant("replacement assistant"),
        Some(Block::Text {
            content: "replacement assistant".into(),
        }),
    );
    assert_eq!(replacement_user_idx, TARGET_HISTORY_INDEX);
    assert_eq!(replacement_assistant_idx, TARGET_HISTORY_INDEX + 1);
    app.session.sync_session_snapshot();
    app.session.save_session_and_flush();

    let reader = session_reader(&app, &id);
    let snapshot = reader.state().expect("read replaced session");
    assert_eq!(
        snapshot.head.history_len.get() as usize,
        TARGET_HISTORY_INDEX + 2
    );
    assert_eq!(
        snapshot.head.transcript_record_count.get() as usize,
        TARGET_HISTORY_INDEX + 2
    );
    let records = stored_transcript(&reader);
    assert_eq!(
        &records[..TARGET_HISTORY_INDEX],
        expected_record_prefix.as_slice()
    );
    assert_eq!(
        records[TARGET_HISTORY_INDEX].history_idx,
        Some(TARGET_HISTORY_INDEX as u64)
    );
    assert_eq!(records[TARGET_HISTORY_INDEX].first_line, "replacement user");
    assert_eq!(
        records[TARGET_HISTORY_INDEX + 1].history_idx,
        Some(TARGET_HISTORY_INDEX as u64 + 1)
    );
    assert_eq!(
        records[TARGET_HISTORY_INDEX + 1].first_line,
        "replacement assistant"
    );

    assert!(app.resume_session(&id));
    assert_eq!(
        app.session
            .session_history_range(TARGET_HISTORY_INDEX..TARGET_HISTORY_INDEX + 2)
            .unwrap(),
        vec![user("replacement user"), assistant("replacement assistant")]
    );
}

#[test]
fn rewind_turns_use_history_identity_and_restore_original_user_input() {
    let mut app = TestApp::builder().build();
    let mut session = app.session.conversation.session().clone();
    session.history = vec![
        HistoryItem::user(protocol::compaction_summary_content("compacted context")),
        HistoryItem::User {
            content: Content::Parts(vec![
                protocol::ContentPart::Text {
                    text: "expanded command".into(),
                },
                protocol::ContentPart::ImageUrl {
                    url: "data:image/png;base64,AAAA".into(),
                    label: Some("diagram".into()),
                },
            ]),
            display: Some("/inspect".into()),
            command: true,
            sent_at_ms: None,
            image_placement: None,
        },
        assistant("done"),
    ];
    app.session
        .conversation
        .document_mut()
        .replace_session(session, None);
    app.show_history();

    assert_eq!(
        app.session.rewind_turns().unwrap(),
        vec![RewindTurn {
            history_idx: 1,
            label: "/inspect [diagram]".into(),
        }]
    );
    assert_eq!(
        app.rewind_to_history(1),
        Some((
            "/inspect [diagram]".into(),
            vec![("diagram".into(), "data:image/png;base64,AAAA".into())],
        ))
    );
}

#[test]
fn rewind_to_start_persists_empty_history_and_record_delete() {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.first_user_message = Some("old user".into());
    session.history = vec![user("old user"), assistant("old assistant")];

    app.load_session(session);
    app.session
        .shutdown_persist()
        .expect("persist and close loaded fixture actor");

    let id = app.session_id();
    app.rewind_to_start();
    app.save_session();
    app.flush_persist();

    let reader = session_reader(&app, &id);
    let state = reader.state().expect("read rewound state");
    assert!(stored_history(&reader).is_empty());
    assert!(stored_transcript(&reader).is_empty());
    assert_eq!(state.head.history_len.get(), 0);
    assert_eq!(state.head.transcript_record_count.get(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_stops_awaited_jobs_of_removed_turns_and_keeps_servers() {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.history = vec![user("one"), assistant("a1"), user("two"), assistant("a2")];
    app.load_session(session);
    let spawn = |app: &TestApp, notify: bool| {
        let jobs = app.session.core.jobs.clone();
        let cwd = app.tui.core.env.cwd().to_path_buf();
        async move {
            jobs.spawn_background_with_notification(
                "sleep 30",
                None,
                &smelt_tools::process::ShellSpec::default(),
                &cwd,
                std::time::Instant::now(),
                notify,
            )
            .await
            .expect("spawn background job")
        }
    };
    spawn(&app, true).await;
    let server = spawn(&app, false).await;

    app.rewind_to_history(2).expect("rewind to second turn");

    let running: Vec<String> = app
        .session
        .core
        .jobs
        .list()
        .into_iter()
        .map(|j| j.id)
        .collect();
    assert_eq!(running, vec![server]);
    assert_eq!(
        app.toast().map(|n| n.summary).as_deref(),
        Some("rewind stopped 1 background task")
    );
    app.session.stop_shell_jobs();
}

#[test]
fn rewind_reports_native_background_work_it_stops() {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.history = vec![user("one"), assistant("a1"), user("two"), assistant("a2")];
    app.load_session(session);
    app.session.core.native_session = Some(app.session_id());
    app.session
        .core
        .set_native_processes(vec![protocol::NativeProcess {
            id: "claude-code:task".into(),
            command: "npm run dev".into(),
            description: None,
            started_at_ms: 0,
            background: true,
            agent_id: None,
            call_id: Some("bash-1".into()),
            output: String::new(),
        }]);

    app.rewind_to_history_index(2);
    app.wait_for_rewind();

    assert_eq!(
        app.toast().map(|n| n.summary).as_deref(),
        Some("rewind stopped 1 background task")
    );
}

#[test]
fn a_block_added_while_a_rewind_is_saved_ends_the_saved_transcript() {
    const TARGET_HISTORY_INDEX: usize = 13;
    let expected = "exact first line\nexact second line\nexact final line";
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(
        (0usize..1_200)
            .map(|index| {
                if index == TARGET_HISTORY_INDEX || index.is_multiple_of(2) {
                    user(if index == TARGET_HISTORY_INDEX {
                        expected
                    } else {
                        "ordinary user turn"
                    })
                } else {
                    assistant("ordinary assistant turn")
                }
            })
            .collect(),
    );
    app.show_history();
    app.save_session_and_flush();

    let session_id = app.session_id();
    let expected_record_prefix = stored_transcript(&session_reader(&app, &session_id))
        .into_iter()
        .take(TARGET_HISTORY_INDEX)
        .collect::<Vec<_>>();
    assert_eq!(expected_record_prefix.len(), TARGET_HISTORY_INDEX);
    let release_commit = app.pause_persistence();
    app.rewind_to_history_index(TARGET_HISTORY_INDEX);
    app.wait_for_rewind();
    app.render_silent();
    assert_eq!(app.prompt_source(), expected);
    let remaining_origins = app
        .session
        .conversation
        .records()
        .history()
        .blocks()
        .iter()
        .filter_map(|id| {
            app.session
                .conversation
                .records()
                .history()
                .block_origin(*id)
        })
        .collect::<Vec<_>>();
    assert!(
        remaining_origins.iter().all(|origin| {
            !matches!(origin, smelt_core::BlockOrigin::History(index) if *index >= TARGET_HISTORY_INDEX)
        }),
        "rewind retained stale transcript origins: {remaining_origins:?}"
    );

    app.push_transcript_block(Block::Thinking {
        title: None,
        summary_titles: Vec::new(),
        kind: protocol::ReasoningKind::Raw,
        content: "newer generation while truncation is in flight".into(),
    });
    app.save_session();
    release_commit.send(()).expect("release truncating save");
    let outcome = app.flush_persist();
    assert!(
        matches!(
            outcome,
            smelt_session::writer::PersistenceFlushOutcome::Durable
        ),
        "newer save should converge after truncation: {outcome:?}"
    );
    assert!(
        app.toast().is_none(),
        "save race should not surface a persistence failure: {:?}",
        app.toast()
    );
    let reader = session_reader(&app, &session_id);
    let state = reader.state().expect("read rewound session state");
    assert_eq!(state.head.history_len.get() as usize, TARGET_HISTORY_INDEX);
    assert_eq!(
        state.head.transcript_record_count.get() as usize,
        TARGET_HISTORY_INDEX + 1
    );
    let records = stored_transcript(&reader);
    assert_eq!(records.len(), TARGET_HISTORY_INDEX + 1);
    assert_eq!(
        &records[..TARGET_HISTORY_INDEX],
        expected_record_prefix.as_slice()
    );
    let tail = records.last().expect("new transcript tail");
    assert_eq!(tail.history_idx, None);
    assert!(
        tail.first_line
            .contains("newer generation while truncation is in flight"),
        "unexpected transcript tail: {tail:#?}"
    );
}

#[test]
fn app_rewind_marks_context_tokens_stale_for_different_model() {
    let mut app = TestApp::builder().build();
    let old_identity = smelt_session::ContextTokenIdentity {
        model: Some("old-model".into()),
        api_base: Some("https://old.example".into()),
        provider_type: Some("old-provider".into()),
    };
    let mut session = app.new_session();
    session.history = vec![user("a"), assistant("b")];
    session.context_tokens = Some(50);
    session.context_tokens_history_len = Some(2);
    session.context_token_identity = Some(old_identity.clone());
    session.display_context_tokens = Some(50);
    session.display_context_token_identity = Some(old_identity);
    session.snapshot_context_at(session.history.len());
    session.history.extend([user("c"), assistant("d")]);
    app.load_session(session);

    let restored = app.rewind_to_history(2).expect("second user turn");

    assert_eq!(restored.0, "c");
    assert_eq!(
        app.session.conversation.session().display_context_tokens(),
        Some(50)
    );
    assert!(app
        .session
        .conversation
        .session()
        .display_context_tokens_stale(&app.active_context_token_identity()));
    assert!(app.session.conversation.session().context_tokens.is_none());
}

#[test]
fn app_rewind_restores_turn_tps_snapshot() {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.history = vec![user("a"), assistant("b")];
    session.turn_metas.push((
        2,
        protocol::TurnMeta {
            elapsed_ms: 10,
            avg_tps: Some(20.0),
            display_tps: Some(20.0),
            interrupted: false,
        },
    ));
    session.history.extend([user("c"), assistant("d")]);
    session.turn_metas.push((
        4,
        protocol::TurnMeta {
            elapsed_ms: 20,
            avg_tps: Some(50.0),
            display_tps: Some(50.0),
            interrupted: false,
        },
    ));
    app.load_session(session);

    let restored = app.rewind_to_history(2).expect("second user turn");

    assert_eq!(restored.0, "c");
    assert_eq!(app.session_message_count(), 2);
    assert_eq!(app.session.conversation.session().turn_metas.len(), 1);
    assert_eq!(app.session.working.display_tps(), Some(20.0));
}

#[test]
fn app_rewind_restores_carried_tps_snapshot_without_turn_samples() {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.history = vec![user("a"), assistant("b")];
    session.turn_metas.push((
        2,
        protocol::TurnMeta {
            elapsed_ms: 10,
            avg_tps: Some(20.0),
            display_tps: Some(20.0),
            interrupted: false,
        },
    ));
    session.history.extend([user("c"), assistant("d")]);
    session.turn_metas.push((
        4,
        protocol::TurnMeta {
            elapsed_ms: 20,
            avg_tps: None,
            display_tps: Some(20.0),
            interrupted: false,
        },
    ));
    session.history.extend([user("e"), assistant("f")]);
    session.turn_metas.push((
        6,
        protocol::TurnMeta {
            elapsed_ms: 30,
            avg_tps: Some(50.0),
            display_tps: Some(50.0),
            interrupted: false,
        },
    ));
    app.load_session(session);

    let restored = app.rewind_to_history(4).expect("third user turn");

    assert_eq!(restored.0, "e");
    assert_eq!(app.session_message_count(), 4);
    assert_eq!(app.session.conversation.session().turn_metas.len(), 2);
    assert_eq!(app.session.working.turn_meta().unwrap().avg_tps, None);
    assert_eq!(app.session.working.display_tps(), Some(20.0));
}
