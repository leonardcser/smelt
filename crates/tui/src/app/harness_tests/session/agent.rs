use super::*;

fn session_reader(app: &TestApp) -> smelt_store::SessionReader {
    app.session
        .core
        .sessions
        .reader(&app.session_id())
        .expect("open stored session")
}

fn stored_history(reader: &smelt_store::SessionReader) -> Vec<protocol::HistoryItem> {
    let head = reader.head().expect("read session head");
    reader
        .history_range(0, head.history_len.get())
        .expect("read session history")
}

fn stored_last_turn_id(app: &TestApp) -> u64 {
    session_reader(app)
        .state()
        .expect("read session state")
        .metadata
        .last_turn_id
}

#[test]
fn conversation_cancels_context_updates_that_restore_committed_state() {
    let mut app = TestApp::builder().build();
    app.session
        .conversation
        .append_history_item(HistoryItem::note(protocol::HistoryNote::named_context(
            "project",
            "committed",
        )));

    app.session
        .set_context_note("project".into(), Some("pending".into()));
    assert_eq!(app.session.conversation.pending.appends().len(), 1);
    app.session
        .set_context_note("project".into(), Some("committed".into()));
    assert_eq!(app.session.conversation.pending.appends().len(), 0);

    app.session.set_context_note("project".into(), None);
    assert_eq!(app.session.conversation.pending.appends().len(), 1);
    app.session
        .set_context_note("project".into(), Some("committed".into()));
    assert_eq!(app.session.conversation.pending.appends().len(), 0);
}

#[test]
fn a_tool_hook_can_cancel_the_turn_that_runs_the_tool() {
    let mut app = TestApp::builder().build();
    app.run_session_lua("smelt.events.on('tool_start', function() smelt.engine.cancel() end)")
        .expect("register hook");
    app.start_submitted_turn("prompt");
    let _ = app.drain_engine_sends();

    app.feed_one(SourceEvent::engine(EngineEvent::RequestPermission {
        invocation_id: protocol::InvocationId::new(1),
        request_id: 1,
        call_id: "call-1".into(),
        tool_name: "bash".into(),
        provider: None,
        native: None,
        args: Default::default(),
        called_at_ms: 0,
        summary: protocol::StyledLines::from_plain("bash"),
        access: protocol::Access::Write,
    }));

    assert!(!app.agent_running());
    assert_eq!(app.open_confirm_count(), 0);
    assert!(app.pending_tool_invocation_ids().is_empty());
    let sends = app.drain_engine_sends();
    let cancels = sends
        .iter()
        .filter(|sent| matches!(sent, protocol::UiCommand::Cancel));
    assert_eq!(cancels.count(), 1, "{sends:?}");
    app.assert_invariants();
}

fn delivery_blocks(app: &TestApp) -> Vec<String> {
    let history = app.tui.transcript.history();
    history
        .blocks()
        .iter()
        .filter_map(|id| history.block(*id))
        .filter_map(|block| match block {
            Block::Delivery { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn user_blocks(app: &TestApp) -> Vec<String> {
    let history = app.tui.transcript.history();
    history
        .blocks()
        .iter()
        .filter_map(|id| history.block(*id))
        .filter_map(|block| match block {
            Block::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn large_saved_session_app(history_len: usize) -> TestApp {
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.first_user_message = Some("old user 0".into());
    session.history = (0..history_len)
        .map(|idx| {
            if idx.is_multiple_of(2) {
                HistoryItem::user(Content::text(format!("old user {idx}")))
            } else {
                HistoryItem::Assistant(protocol::AssistantStep::terminal(
                    Some(Content::text(format!("old assistant {idx}"))),
                    None,
                    Vec::new(),
                ))
            }
        })
        .collect();
    app.load_session(session);
    app.session.ensure_current_context_note();
    app.session.apply_pending_history_appends_for_request();
    app.save_session();
    app.flush_persist();
    app
}

#[test]
fn starting_user_turn_dismisses_visible_notification() {
    let mut app = TestApp::builder().build();
    app.session
        .notify_turn_error_sticky("rate limit exceeded".to_string());
    assert!(app.toast().is_some());

    app.start_submitted_turn("try again");

    assert!(app.toast().is_none());
}

#[test]
fn literal_submission_reports_missing_model_to_the_waiter() {
    let mut app = TestApp::builder().without_model().build();
    let (reply, receipt) = smelt_core::host::TurnReply::channel();
    app.session
        .submit_literal(Literal {
            content: Content::text("hello"),
            sent_at_ms: 0,
            reply: Some(reply),
        })
        .unwrap();
    app.session.start_next_queued_input_if_idle();
    assert!(
        matches!(receipt.state(), smelt_core::host::SubmissionState::Failed { error } if error.to_string().contains("no model"))
    );
    assert!(!app.session.queue().has_waiting());
}

#[test]
fn steer_that_cannot_start_a_turn_stays_queued() {
    let mut app = TestApp::builder().without_model().build();
    app.session
        .submit_literal(Literal {
            content: Content::text("hello"),
            sent_at_ms: 0,
            reply: None,
        })
        .unwrap();
    app.start_next_queued_input_if_idle();
    assert_eq!(app.state().queued_inputs, ["hello"]);
}

#[test]
fn unqueueing_leaves_messages_from_agents_out_of_the_prompt() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua("_G.busy = smelt.work.busy('busy')"));
    app.push_queued_message("mine".to_string());
    app.session
        .enqueue_delivery(protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::AgentMessage {
                from: "peer".into(),
            },
            "theirs",
        ))
        .unwrap();
    app.sync();
    assert!(app.tui.unqueue());
    app.sync();
    assert_eq!(app.state().prompt_text, "mine");
    assert_eq!(app.session.queue().len(), 1);
}

#[test]
fn starting_user_turn_dismisses_turn_start_failure() {
    let mut app = TestApp::builder().build();
    app.tui.notify_operation_error_sticky(
        smelt_core::signals::NotificationOperation::TurnStart,
        "missing credentials".to_string(),
    );

    app.start_submitted_turn("try again");

    assert!(app.toast().is_none());
}

#[test]
fn starting_user_turn_preserves_session_notification() {
    let mut app = TestApp::builder().build();
    let session_id = app.session_id();
    app.session
        .notify_session_error_sticky("session failure".to_string());

    app.start_submitted_turn("try again");

    assert!(app.toast().is_some_and(|notification| {
        notification.scope == "session"
            && notification.session_id == Some(session_id)
            && notification.summary == "session failure"
    }));
}

#[test]
fn starting_user_turn_preserves_application_notification() {
    let mut app = TestApp::builder().build();
    app.session
        .notify_application_error_sticky("application failure".to_string());

    app.start_submitted_turn("try again");

    assert!(app.toast().is_some_and(|notification| {
        notification.scope == "application" && notification.summary == "application failure"
    }));
}

#[test]
fn starting_command_continuation_dismisses_visible_notification() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("previous");
    app.discard_turn(TurnEnd::Complete);
    app.wait_for_turn_dispatch();
    app.session
        .notify_turn_error_sticky("quota exceeded".to_string());
    assert!(app.toast().is_some());

    app.session.begin_command_turn(
        "continue".into(),
        String::new(),
        CommandScope::default(),
        CommandTurnStart::ContinueFromLast,
    );
    app.wait_for_turn_dispatch();

    assert!(app.toast().is_none());
}

#[test]
fn user_turn_commits_request_before_dispatch_without_duplicate_history() {
    let mut app = TestApp::builder().build();

    app.start_submitted_turn("first request");

    assert!(matches!(
        app.session.conversation.document().history().items().last(),
        Some(HistoryItem::User { content, .. }) if content.text_content() == "first request"
    ));
    let payload = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|cmd| match cmd {
            protocol::UiCommand::StartTurn(payload) => Some(payload),
            _ => None,
        })
        .expect("turn dispatched");
    assert_eq!(
        payload.history.items().unwrap().items.len(),
        app.session.conversation.history_len() - 1
    );
    assert_eq!(
        payload.input.provider_content().text_content(),
        "first request"
    );

    app.flush_persist();
    let loaded = app
        .session
        .core
        .sessions
        .load_full(app.session.conversation.id())
        .expect("session saved");
    assert!(matches!(
        loaded.history.last(),
        Some(HistoryItem::User { content, .. }) if content.text_content() == "first request"
    ));
}

#[test]
fn terminal_turn_saves_final_history_and_turn_id() {
    let mut app = TestApp::builder().build();
    app.start_submitted_turn("finish me");
    let turn_id = app.current_turn_id().unwrap();
    app.session_append_history(HistoryItem::assistant(protocol::AssistantStep::terminal(
        Some(Content::text("finished")),
        None,
        Vec::new(),
    )));

    app.discard_turn(TurnEnd::Complete);
    app.session.save_session_and_flush();

    assert_eq!(stored_last_turn_id(&app), turn_id);
    assert!(matches!(
        stored_history(&session_reader(&app)).last(),
        Some(HistoryItem::Assistant { .. })
    ));
}

#[test]
fn escape_interrupt_is_not_blocked_by_busy_persistence() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.start_submitted_turn("interrupt while persistence is busy");
    app.press(crossterm::event::KeyCode::Esc);
    assert!(app.agent_running(), "first Escape is the local Vim action");
    app.flush_persist();
    let release = app.pause_persistence();

    app.press(crossterm::event::KeyCode::Esc);
    release.send(()).expect("resume persistence actor");

    assert!(!app.agent_running(), "Escape cancels the agent");
    let flush = app.flush_persist();
    assert!(
        matches!(
            flush,
            smelt_session::writer::PersistenceFlushOutcome::Durable
        ),
        "cancel did not become durable: {flush:?}"
    );
}

#[test]
fn first_message_rewind_restores_input_while_the_writer_is_busy() {
    for vim in [false, true] {
        for to_start in [false, true] {
            let mut app = TestApp::builder().with_vim(vim).build();
            app.start_submitted_turn("first request");
            app.flush_persist();
            let turn_id = app.session.conversation.turns.active_id().unwrap();
            let release = app.pause_persistence();

            if to_start {
                app.rewind_to_start();
                app.type_text("first request");
            } else {
                app.press(crossterm::event::KeyCode::Esc);
                app.press(crossterm::event::KeyCode::Esc);
                app.wait_for_rewind();
            }
            assert!(!app.agent_running());
            assert_eq!(app.state().prompt_text, "first request");
            assert!(app.session.conversation.turns.pause.is_none());
            assert!(app
                .model_history()
                .iter()
                .all(|item| !matches!(item, HistoryItem::User { .. })));

            app.press(crossterm::event::KeyCode::Enter);
            app.wait_for_turn_dispatch();
            assert!(app.agent_running());
            assert!(app.state().queued_inputs.is_empty());
            release.send(()).unwrap();
            let flush = app.flush_persist();
            assert!(
                matches!(
                    flush,
                    smelt_session::writer::PersistenceFlushOutcome::Durable
                ),
                "{flush:?}"
            );
            assert!(!app.session.queue().has_waiting());
            assert_eq!(
                app.model_history().iter().filter(|item| matches!(item, HistoryItem::User { content, .. } if content.text_content() == "first request")).count(),
                1
            );
            assert_ne!(app.session.conversation.turns.active_id(), Some(turn_id));
        }
    }
}

#[test]
fn rewind_during_active_turn_is_not_blocked_by_persistence() {
    let mut app = large_saved_session_app(4);
    let rewind_history_idx = app.session.rewind_turns().unwrap()[0].history_idx;
    app.start_submitted_turn("rewind this active turn");
    app.flush_persist();
    let release = app.pause_persistence();

    app.rewind_to_history_index(rewind_history_idx);
    release.send(()).expect("resume persistence actor");

    assert!(!app.agent_running(), "rewind cancels the active turn");
    app.wait_for_rewind();
    app.flush_persist();
    assert_eq!(stored_history(&session_reader(&app)).len(), 0);
}

#[test]
fn fork_waits_for_busy_persistence_without_blocking_the_ui() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
        "durable fork baseline",
    )));
    app.session.save_session_and_flush();
    let original_id = app.session_id();
    app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
        "preserve before fork",
    )));
    let session_ids_before = app
        .session
        .core
        .sessions
        .store()
        .ids_with_prefix("", u32::MAX)
        .expect("list sessions before fork");
    let release = app.pause_persistence();

    app.run_lua_result("smelt.session.fork()").expect("fork");

    assert_eq!(
        app.session.conversation.id(),
        original_id,
        "a fork that is not saved keeps the current session"
    );
    assert_eq!(
        app.session
            .core
            .sessions
            .store()
            .ids_with_prefix("", u32::MAX)
            .expect("list sessions after fork"),
        session_ids_before,
        "a waiting fork does not publish a partial destination"
    );
    release.send(()).expect("resume persistence actor");
    app.wait_until("the fork is shown", |app| app.session_id() != original_id);
    assert_eq!(stored_history(&session_reader(&app)).len(), 2);
}

#[test]
fn fork_that_cannot_be_saved_keeps_the_session_writable() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
        "durable fork baseline",
    )));
    app.session.save_session_and_flush();
    let original_id = app.session_id();
    app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
        "unsaved before fork",
    )));
    app.inject_commit_failure(smelt_store::StoreError::Cancelled);

    app.run_lua_result("smelt.session.fork()").expect("fork");
    app.wait_until("the failure is told", |app| app.toast().is_some());
    app.session.drain_persist_reports();

    assert_eq!(app.session_id(), original_id);
    assert!(!app.session_is_read_only());
    app.session.save_session_and_flush();
    assert_eq!(stored_history(&session_reader(&app)).len(), 2);
}

#[test]
fn deleting_a_fork_source_keeps_the_fork_while_its_writer_is_busy() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::note(protocol::HistoryNote::context(
        "fork before delete",
    )));
    app.session.push_block(smelt_core::Block::Text {
        content: "fork before delete transcript".into(),
    });
    app.session.save_session_and_flush();
    let source_id = app.session_id();
    app.fork_session();
    assert_ne!(app.session.conversation.id(), source_id);
    app.set_lua_string_global("SOURCE_SESSION_ID", source_id.clone())
        .expect("install source session id");
    let release = app.pause_persistence();

    let result = app.run_lua_result("assert(smelt.sessions.delete(SOURCE_SESSION_ID))");

    release.send(()).expect("resume persistence actor");
    assert!(result.is_ok(), "{result:?}");
    app.wait_until("the source is deleted", |app| {
        app.session.core.sessions.reader(&source_id).is_err()
    });
    app.flush_persist();
    assert_eq!(stored_history(&session_reader(&app)).len(), 1);
}

#[test]
fn session_load_rebuilds_the_transcript_of_a_session_saved_without_one() {
    let mut app = TestApp::builder().build();
    let mut target = app.new_session();
    target
        .history
        .push(protocol::HistoryItem::user(protocol::Content::text(
            "recordless prompt",
        )));
    target.history.push(protocol::HistoryItem::assistant(
        protocol::AssistantStep::terminal(
            Some(protocol::Content::text("recordless reply")),
            None,
            Vec::new(),
        ),
    ));
    let target_id = target.id.clone();
    app.session
        .core
        .sessions
        .save(&target)
        .expect("save recordless resume target");
    app.set_lua_string_global("TARGET_SESSION_ID", target_id.clone())
        .expect("install target session id");

    app.run_lua_result("smelt.sessions.load(TARGET_SESSION_ID)")
        .expect("request session load through the user-facing API");
    app.wait_for_session_lifecycle();

    assert_eq!(app.session.conversation.id(), target_id);
    let shows_prompt = app
        .tui
        .transcript
        .history()
        .block_records()
        .iter()
        .any(|record| {
            matches!(
                &record.block,
                smelt_transcript::transcript_model::Block::User { text, .. }
                    if text == "recordless prompt"
            )
        });
    assert!(shows_prompt, "the transcript is rebuilt from the history");
    app.save_session_and_flush();
    let head = session_reader(&app).state().expect("read session").head;
    assert!(
        head.transcript_record_count.get() > 0,
        "the rebuilt records are saved"
    );
    assert_eq!(head.history_len.get(), 2);
}

#[test]
fn title_target_beyond_current_history_is_rejected() {
    let mut app = TestApp::builder().build();
    app.session_append_history(HistoryItem::user(Content::text("current request")));
    let history_len = app.session_message_count();
    let snapshots = app
        .session
        .conversation
        .session()
        .metadata_snapshots
        .clone();

    app.set_session_title(
        "Future title".into(),
        "future-title".into(),
        Some(history_len + 1),
    );

    assert_eq!(app.session.conversation.session().title, None);
    assert_eq!(
        app.session.conversation.session().metadata_snapshots,
        snapshots
    );
}

#[test]
fn session_resume_interrupts_running_turn_without_redispatch() {
    let runtime = tempfile::tempdir().expect("create shared runtime root");
    let session_id;
    let turn_id;
    {
        let mut app = TestApp::builder().with_runtime_home(runtime.path()).build();
        app.start_submitted_turn("before restart");
        turn_id = app.current_turn_id().expect("turn starts");
        let _ = app.flush_persist();
        session_id = app.session_id();
        assert_eq!(stored_last_turn_id(&app), turn_id);
    }

    let mut resumed = TestApp::builder().with_runtime_home(runtime.path()).build();
    resumed.clear_actions();
    resumed.show_session(&session_id);
    assert!(resumed.session.conversation.open().writer_is_opening());
    let title = resumed.session.conversation.session().title.clone();
    resumed
        .run_session_lua("smelt.session.set_title('blocked while opening')")
        .unwrap();
    resumed.sync();
    assert_eq!(resumed.session.conversation.session().title, title);
    assert!(resumed.toast().unwrap().summary.contains("still opening"));
    resumed.wait_for_session_lifecycle();

    assert_eq!(
        resumed.session_id(),
        session_id,
        "resume failed: {:?}",
        resumed.toast()
    );
    assert!(!resumed.agent_running());
    assert!(resumed.actions().iter().all(|action| !matches!(
        action,
        Action::EngineSend(command)
            if matches!(command.as_ref(), protocol::UiCommand::StartTurn(_))
    )));
    assert_eq!(
        resumed
            .session
            .conversation
            .document()
            .turns()
            .last()
            .map(|turn| turn.id),
        Some(turn_id)
    );
    assert!(!resumed.session.conversation.open().is_read_only());
    resumed.start_submitted_turn("after restart");
    assert_eq!(resumed.current_turn_id(), Some(turn_id + 1));
}

#[test]
fn request_start_dispatches_store_history_without_full_reads() {
    const BASE_HISTORY_LEN: usize = 128;
    let mut app = large_saved_session_app(BASE_HISTORY_LEN);
    let old_history_len = app.session.session_history_len();
    assert!(old_history_len >= BASE_HISTORY_LEN);

    smelt_perf::perf::set_enabled(true);
    smelt_perf::perf::clear();
    app.start_submitted_turn("new request");
    let snapshot = smelt_perf::perf::snapshot();
    smelt_perf::perf::set_enabled(false);

    assert_no_full_session_reads(&snapshot);
    assert!(snapshot.value("store:commit:history_rows").max <= 1);
    assert!(snapshot.value("store:commit:transcript_ops").max <= 1);

    let payload = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|cmd| match cmd {
            protocol::UiCommand::StartTurn(payload) => Some(payload),
            _ => None,
        })
        .expect("turn dispatched");
    assert_eq!(
        payload.history.items().unwrap().coordinates,
        protocol::ModelHistoryCoordinates::canonical()
    );
    assert_eq!(
        payload.history.items().unwrap().items.len(),
        old_history_len
    );
    assert_eq!(
        payload.input.provider_content().text_content(),
        "new request"
    );
    assert_eq!(app.session.session_history_len(), old_history_len + 1);
}

#[test]
fn request_start_appends_clear_for_deep_named_context() {
    const TRAILING_HISTORY_LEN: usize = 1024;
    let mut app = TestApp::builder().build();
    let mut session = app.new_session();
    session.first_user_message = Some("old user".into());
    session
        .history
        .push(HistoryItem::note(protocol::HistoryNote::named_context(
            "goal", "old goal",
        )));
    session.history.extend((0..TRAILING_HISTORY_LEN).map(|idx| {
        if idx.is_multiple_of(2) {
            HistoryItem::user(Content::text(format!("old user {idx}")))
        } else {
            HistoryItem::Assistant(protocol::AssistantStep::terminal(
                Some(Content::text(format!("old assistant {idx}"))),
                None,
                Vec::new(),
            ))
        }
    }));
    app.load_session(session);
    app.session.ensure_current_context_note();
    app.session.apply_pending_history_appends_for_request();
    app.save_session();
    app.flush_persist();

    app.session.set_context_note("goal".into(), None);
    smelt_perf::perf::set_enabled(true);
    smelt_perf::perf::clear();
    app.start_submitted_turn("new request");
    let snapshot = smelt_perf::perf::snapshot();
    smelt_perf::perf::set_enabled(false);

    assert_no_full_session_reads(&snapshot);
    assert!(snapshot.value("store:commit:history_rows").max <= 2);
    assert_eq!(snapshot.value("store:commit:history_rows_deleted").max, 0);
    let tail = app
        .session
        .session_history_range(
            app.session_message_count().saturating_sub(2)..app.session_message_count(),
        )
        .unwrap();
    assert!(tail[0]
        .as_note()
        .is_some_and(|note| note.context_name() == Some("goal") && note.text().is_empty()));
    assert!(matches!(tail[1], HistoryItem::User { .. }));
}

#[test]
fn command_turn_metadata_snapshot_matches_committed_request() {
    let mut app = TestApp::builder().build();

    app.ensure_writer_ready();
    assert!(app
        .session
        .begin_command_turn(
            "/fix".into(),
            "fix it".into(),
            CommandScope::default(),
            CommandTurnStart::Fresh
        )
        .is_accepted());
    app.wait_for_turn_dispatch();
    assert!(app.agent_running(), "test app has a usable model");

    assert_eq!(
        app.session
            .conversation
            .session()
            .first_user_message
            .as_deref(),
        Some("/fix")
    );
    assert_eq!(
        app.session
            .conversation
            .session()
            .metadata_snapshots
            .as_slice()
            .last()
            .map(|(idx, _)| *idx),
        Some(app.session_message_count())
    );
    assert!(matches!(
        app.session_history().last(),
        Some(HistoryItem::User {
            display: Some(display),
            command: true,
            ..
        }) if display == "/fix"
    ));
    let transcript = app.tui.transcript.history();
    assert!(transcript
        .blocks()
        .last()
        .and_then(|id| transcript.block(*id))
        .is_some_and(|block| matches!(
            block,
            Block::User {
                text,
                command: true,
                ..
            } if text == "/fix"
        )));
    assert!(app.drain_engine_sends().into_iter().any(|command| matches!(
        command,
        protocol::UiCommand::StartTurn(payload)
            if matches!(payload.input, protocol::StartTurnInput::User { command: true, .. })
    )));
}

#[test]
fn expanding_at_file_records_absolute_path_as_read() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("note.txt");
    std::fs::write(&file, "hello\nworld").unwrap();

    let mut app = TestApp::builder().with_cwd(tmp.path()).build();
    app.type_text("summarize @note.txt");
    app.press(crossterm::event::KeyCode::Esc);
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    let expanded = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::StartTurn(payload) => {
                Some(payload.input.provider_content().text_content().into_owned())
            }
            _ => None,
        })
        .expect("prepared request");

    let path = file.to_string_lossy();
    assert!(expanded.contains(&format!(
        "<attached_file path=\"{path}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">"
    )));
    assert!(expanded.contains("Called the read_file tool with the following input:"));
    assert!(expanded.contains("\nhello"));
    assert!(app.session.core.files.has(&path));
}

#[test]
fn expanding_at_notebook_uses_notebook_renderer() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("nb.ipynb");
    std::fs::write(
        &file,
        r##"{"cells":[{"cell_type":"markdown","id":"intro","source":["# Title\n"]}]}"##,
    )
    .unwrap();

    let mut app = TestApp::builder().with_cwd(tmp.path()).build();
    app.type_text("summarize @nb.ipynb");
    app.press(crossterm::event::KeyCode::Esc);
    app.press(crossterm::event::KeyCode::Enter);
    app.wait_for_turn_dispatch();
    let expanded = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|command| match command {
            protocol::UiCommand::StartTurn(payload) => {
                Some(payload.input.provider_content().text_content().into_owned())
            }
            _ => None,
        })
        .expect("prepared request");

    let path = file.to_string_lossy();
    assert!(expanded.contains(&format!(
        "<attached_file path=\"{path}\" tool=\"read_file\" already_read=\"true\" source=\"user_attachment\">"
    )));
    assert!(expanded.contains("Called the read_file tool with the following input:"));
    assert!(expanded.contains("--- Cell 0 [markdown] id=intro ---"));
    assert!(app.session.core.files.has(&path));
}

#[test]
fn lua_delivery_starts_idle_turn_and_stages_messages_while_running() {
    let mut app = TestApp::builder().build();
    app.session.eval_lua::<()>("assert(smelt.session.deliver({event='custom', topic='alarm', label='Review due', body='Check CI'}))").unwrap();
    app.session.start_next_queued_input_if_idle();
    app.wait_for_turn_dispatch();
    assert_eq!(delivery_blocks(&app), vec!["Review due"]);
    assert!(user_blocks(&app).is_empty());
    app.session
        .eval_lua::<()>(
            "assert(smelt.session.deliver({event='agent_message', from='peer', body='CI passed'}))",
        )
        .unwrap();
    assert_eq!(delivery_blocks(&app), vec!["Review due"]);
    assert_eq!(
        app.session
            .conversation
            .pending
            .appends()
            .last()
            .unwrap()
            .item,
        protocol::HistoryItem::note(protocol::HistoryNote::delivery(
            protocol::DeliveryEvent::AgentMessage {
                from: "peer".into()
            },
            "CI passed"
        ))
    );
}

#[test]
fn idle_job_completion_starts_turn_with_delivery_block() {
    let mut app = TestApp::builder().build();

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "1234".into(),
            name: None,
            exit_code: Some(0),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });

    app.wait_for_turn_dispatch();
    assert!(app.session.agent_is_running());
    assert_eq!(user_blocks(&app), Vec::<String>::new());
    assert_eq!(
        delivery_blocks(&app),
        vec!["background process 1234 finished successfully"]
    );
}

#[test]
fn idle_oom_completion_starts_turn_with_distinct_delivery() {
    let mut app = TestApp::builder().build();

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "proc_123".into(),
            name: None,
            exit_code: None,
            termination: protocol::JobTermination::OutOfMemory,
            output: String::new(),
        });

    app.wait_for_turn_dispatch();
    assert!(app.session.agent_is_running());
    assert_eq!(
        delivery_blocks(&app),
        vec!["background process proc_123 was terminated after an out-of-memory event"]
    );
}

#[test]
fn delivery_resize_keeps_transcript_cursor_in_bounds() {
    let mut app = TestApp::builder().build();

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: String::new(),
            name: None,
            exit_code: None,
            termination: protocol::JobTermination::Signaled,
            output: String::new(),
        });
    app.render_silent();
    app.feed_one(SourceEvent::Resize {
        width: 1,
        height: 12,
    });
    app.render_silent();
    app.feed_one(SourceEvent::Resize {
        width: 50,
        height: 1,
    });
    app.render_silent();

    app.assert_invariants();
}

#[test]
fn running_agent_job_completion_queues_delivery_append() {
    let mut app = TestApp::builder().build();
    app.start_turn(7);

    let before = app
        .session
        .conversation
        .pending
        .appends()
        .iter()
        .map(|append| append.item.clone())
        .collect::<Vec<_>>();

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "4242".into(),
            name: None,
            exit_code: Some(9),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });

    assert!(delivery_blocks(&app).is_empty());
    let expected = protocol::HistoryItem::note(protocol::HistoryNote::delivery(
        protocol::DeliveryEvent::process_ended("4242", Some(9), protocol::JobTermination::Exited)
            .ended_at(protocol::clock::unix_time_ms(app.tui.core.clock.as_ref())),
        "",
    ));
    let after = app
        .session
        .conversation
        .pending
        .appends()
        .iter()
        .map(|append| append.item.clone())
        .collect::<Vec<_>>();
    assert_eq!(&after[..before.len()], before.as_slice());
    assert_eq!(&after[before.len()..], std::slice::from_ref(&expected));

    let delivery_appends: Vec<_> = app
        .session
        .conversation
        .pending
        .appends()
        .iter()
        .filter(|append| append.is_delivery())
        .collect();
    assert_eq!(delivery_appends.len(), 1);
    assert_eq!(delivery_appends[0].item, expected);
}

#[test]
fn queued_delivery_starts_delivery_turn() {
    let mut app = TestApp::builder().build();
    let note = protocol::HistoryNote::notice("background process 77 exited");
    let text = note.text().to_string();

    assert!(
        app.session.start_delivery(note),
        "test app has a usable model"
    );

    app.wait_for_turn_dispatch();
    assert!(app.session.agent_is_running());
    assert_eq!(delivery_blocks(&app), vec![text]);
    assert!(user_blocks(&app).is_empty());
}

#[test]
fn process_status_history_update_stays_out_of_lua_conversation() {
    let mut app = TestApp::builder().build();

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "751225".into(),
            name: None,
            exit_code: Some(1),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });
    app.wait_for_turn_dispatch();
    let turn_id = app
        .session
        .active_agent_turn_id()
        .expect("process turn started");
    let (start_content, current_note) = app
        .drain_engine_sends()
        .into_iter()
        .find_map(|cmd| match cmd {
            protocol::UiCommand::StartTurn(payload) => Some((
                payload.input.provider_content(),
                payload.input.note_ref().cloned(),
            )),
            _ => None,
        })
        .expect("process turn dispatched to engine");
    let current_note = current_note.expect("process turn carries typed note");
    let expected_note = protocol::HistoryNote::delivery(
        protocol::DeliveryEvent::process_ended("751225", Some(1), protocol::JobTermination::Exited)
            .ended_at(protocol::clock::unix_time_ms(app.tui.core.clock.as_ref())),
        "",
    );
    assert_eq!(current_note, expected_note);
    assert_eq!(
        start_content.text_content(),
        protocol::delivery_note(
            protocol::DeliveryChannel::Process,
            "background process 751225 exited with code 1",
            ""
        )
    );

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        protocol::TurnEvent::HistoryUpdated {
            turn_id,
            update: protocol::HistoryDelta::new(
                0,
                vec![
                    HistoryItem::user(Content::text("previous user message")),
                    HistoryItem::note(current_note.clone()),
                ],
            ),
        },
    )));

    assert!(matches!(
        &app.session_history()[1],
        HistoryItem::Note(protocol::HistoryNote::Delivery { text, event, .. })
            if text == "background process 751225 exited with code 1"
                && event.job_id() == Some("751225")
                && event.exit_code() == Some(1)
    ));

    app.run_lua_result(
        r#"
            smelt.spawn(function()
                local rows = smelt.sessions.current():conversation({ view = "content" }).rows
                local contains_marker = false
                for _, row in ipairs(rows) do
                    if string.find(row.text, "%[smelt:process%]") then
                        contains_marker = true
                    end
                end
                read = { #rows, rows[1] and rows[1].text or "", contains_marker }
            end)
            "#,
    )
    .expect("conversation query succeeds");
    app.drive_lua_tasks();
    let (count, first_content, contains_marker): (i64, String, bool) = app
        .eval_lua("return read[1], read[2], read[3]")
        .expect("conversation query returns");

    assert_eq!(count, 1);
    assert_eq!(first_content, "previous user message");
    assert!(!contains_marker);
}

#[test]
fn lua_conversation_limit_returns_recent_rows() {
    let mut app = TestApp::builder().build();
    app.session.conversation.replace_history(vec![
        HistoryItem::user(Content::text("first user")),
        HistoryItem::note(protocol::HistoryNote::named_context("hidden", "note")),
        protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(Content::text("first assistant")),
            None,
            Vec::new(),
        )),
        HistoryItem::user(Content::text("second user")),
        protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
            Some(Content::text("second assistant")),
            None,
            Vec::new(),
        )),
    ]);

    app.run_lua_result(
        r#"
            smelt.spawn(function()
                local rows = smelt.sessions.current():messages({ limit = 2, view = "content" }).rows
                read = { #rows, rows[1] and rows[1].text or "", rows[2] and rows[2].text or "" }
            end)
            "#,
    )
    .expect("conversation limit query succeeds");
    app.drive_lua_tasks();
    let (count, first, second): (i64, String, String) = app
        .eval_lua("return read[1], read[2], read[3]")
        .expect("conversation limit query returns");

    assert_eq!(count, 2);
    assert_eq!(first, "second user");
    assert_eq!(second, "second assistant");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_turn_does_not_kill_registered_background_process() {
    let mut app = TestApp::builder().build();
    let supervisor = app.session.core.jobs.clone();
    let id = supervisor
        .spawn_background(
            "echo alive; sleep 30",
            &smelt_tools::process::ShellSpec::default(),
            &app.tui.core.env.cwd(),
            std::time::Instant::now(),
        )
        .await
        .unwrap();
    app.start_turn(1);

    app.cancel();

    assert!(supervisor.snapshot_output(&id).unwrap().running);
    assert_eq!(supervisor.running_count(), 1);
    let _ = supervisor.stop(&id).await;
}
