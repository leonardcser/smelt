use super::*;

fn searchable_transcript_app() -> TestApp {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app
}

#[test]
fn search_preview_handles_keep_their_identity_across_edits_and_reject_stale_updates() {
    let mut app = searchable_transcript_app();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "first match and second match".into(),
    });
    app.render_silent();
    app.run_lua_result(
        r#"
        local first = assert(smelt.vim.begin_search())
        assert(first:preview('fir'))
        assert(first:preview('first'))
        local second = assert(smelt.vim.begin_search(true))
        assert(not first:cancel())
        assert(not first:confirm('first'))
        assert(second:preview('second'))
        assert(second:confirm('second'))
        assert(not second:cancel())
    "#,
    )
    .unwrap();
    wait_for_search_query(&mut app, "second");
}

fn sparse_display_only_search_app() -> TestApp {
    const COUNT: u64 = 1000;
    sparse_search_app(COUNT, |idx| match idx {
        20 => "early needle".to_string(),
        idx if idx == COUNT - 1 => "tail needle".to_string(),
        _ => format!("block {idx}"),
    })
}

/// A resumed session of `count` stored blocks with `content(idx)` text, of
/// which only the newest load with the tail.
fn sparse_search_app(count: u64, content: impl Fn(u64) -> String) -> TestApp {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    let session_id = app.session_snapshot().id.clone();
    let mut session =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    session.id = session_id.clone();
    session.history = (0..count)
        .map(|idx| protocol::HistoryItem::user(protocol::Content::text(format!("item {idx}"))))
        .collect();
    let records = (0..count)
        .map(|idx| test_block_record(idx, &content(idx)))
        .collect::<Vec<_>>();
    let mut commit = smelt_session::full_commit(&session).unwrap();
    commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
        0, records,
    ));
    let sessions = app.core_probe().sessions.clone();
    sessions
        .store()
        .writer(&session_id)
        .unwrap()
        .commit(&smelt_session::store_identity(&session), &commit)
        .unwrap();
    assert!(app.resume_session(&session_id));
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.render_silent();
    app
}

fn wait_for_live_search(app: &mut TestApp) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if app
            .overlays_probe()
            .search_session()
            .and_then(|session| session.current_range())
            .is_some()
        {
            return;
        }
        if let Some(event) = app.try_recv_app_event() {
            app.handle_app_event(event);
            app.render_silent();
            continue;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "live transcript search did not complete"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn wait_for_search_query(app: &mut TestApp, query: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if app
            .overlays_probe()
            .search_session()
            .is_some_and(|session| session.query == query)
        {
            return;
        }
        if let Some(event) = app.try_recv_app_event() {
            app.handle_app_event(event);
            app.render_silent();
            continue;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "live transcript search for {query:?} did not complete"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Deliver events until no transcript search waits for a window load.
fn settle_search(app: &mut TestApp) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        app.render_silent();
        if app.tui.pending_transcript_search.is_none()
            && !app.tui.conversation.transcript().window_load_is_pending()
        {
            return;
        }
        if let Some(event) = app.try_recv_app_event() {
            app.handle_app_event(event);
            continue;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "deferred transcript search did not settle"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn drain_app_events_for(app: &mut TestApp, duration: std::time::Duration) {
    let deadline = std::time::Instant::now() + duration;
    while std::time::Instant::now() < deadline {
        if let Some(event) = app.try_recv_app_event() {
            app.handle_app_event(event);
            app.render_silent();
        } else {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

/// Take the worker result out of the queue without letting the app apply it yet.
fn take_search_result(app: &mut TestApp, query: &str) -> crate::app::AppEvent {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match app.try_recv_app_event() {
            Some(event) if matches!(&event, crate::app::AppEvent::TranscriptSearchCompleted(result) if result.query == query) => {
                return event
            }
            Some(event) => app.handle_app_event(event),
            None => std::thread::sleep(Duration::from_millis(2)),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no result for {query:?}"
        );
    }
}

fn pending_search_result(app: &mut TestApp) -> crate::app::AppEvent {
    app.type_char('/');
    app.type_text("needle");
    take_search_result(app, "needle")
}

#[test]
fn interrupted_tool_turn_in_a_sparse_transcript_saves() {
    let mut app = sparse_display_only_search_app();
    app.focus_prompt();
    app.type_text("first turn");
    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    let _ = app.flush_persist();
    app.feed_one(crate::app::test_harness::SourceEvent::engine(
        protocol::EngineEvent::Turn(protocol::TurnEvent::ToolStarted {
            invocation_id: protocol::InvocationId::new(1),
            call_id: "call-1".into(),
            tool_name: "read_file".into(),
            args: std::collections::HashMap::new(),
            called_at_ms: 1,
        }),
    ));

    app.type_text("next turn");
    app.press(KeyCode::Enter);
    app.press(KeyCode::Enter);
    assert_eq!(app.state().queued_inputs, vec!["next turn"]);

    app.press(KeyCode::Enter);
    app.wait_for_turn_dispatch();
    assert!(app.agent_running());
    assert!(!app.session_is_read_only());
    assert!(app.state().queued_inputs.is_empty());

    app.set_session_title(
        "Writable sparse interrupt".into(),
        "writable-sparse-interrupt".into(),
        None,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.session_document_has_unflushed_work() {
        assert!(
            std::time::Instant::now() < deadline,
            "deferred save never finished"
        );
        app.tui.save_session_and_flush();
        app.render_silent();
        drain_app_events_for(&mut app, std::time::Duration::from_millis(10));
    }
    let id = app.session_snapshot().id.clone();
    let reader = app.tui.core.sessions.reader(&id).unwrap();
    let state = reader.state().unwrap();
    assert_eq!(
        state.metadata.title.as_deref(),
        Some("Writable sparse interrupt")
    );
    let history = reader
        .history_range(0, state.head.history_len.get())
        .unwrap();
    assert!(history.iter().any(|item| matches!(item,
        protocol::HistoryItem::User { content, .. } if content.text_content() == "next turn")));
}

#[test]
fn transcript_search_places_cursor_at_start_of_matched_grapheme() {
    let mut app = searchable_transcript_app();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "prefix 👩\u{200d}💻 suffix".into(),
    });
    app.render_silent();
    app.tui.submit_search(
        crate::app::TRANSCRIPT_WIN,
        crate::app::search::SearchDirection::Forward,
        "💻".into(),
    );
    settle_search(&mut app);
    let range = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    assert_eq!(
        range.end.byte_col - range.start.byte_col,
        "👩\u{200d}💻".len()
    );
    let win = app.tui.ui.win(crate::app::TRANSCRIPT_WIN).unwrap();
    let buf = app.tui.ui.buf(win.buf).unwrap();
    assert_eq!(win.viewer_doc_cursor(buf), Some(range.start));
}

#[test]
fn transcript_search_renders_and_edits_unicode_by_grapheme() {
    let mut app = searchable_transcript_app();
    let input = "e\u{301}👩\u{200d}💻9\u{fe0f}🇨🇦";
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: format!("prefix {input} suffix").into(),
    });
    app.render_silent();
    app.type_char('/');
    app.type_text(input);
    wait_for_search_query(&mut app, input);

    let frame = app.render_to_frame().text();
    for grapheme in ["e\u{301}", "👩\u{200d}💻", "9\u{fe0f}", "🇨🇦"] {
        assert!(frame.contains(grapheme), "frame: {frame}");
    }
    assert!(app
        .overlays_probe()
        .search_session()
        .is_some_and(|session| session.query == input));

    app.press(KeyCode::Left);
    app.press(KeyCode::Backspace);
    app.press(KeyCode::Delete);
    wait_for_search_query(&mut app, "e\u{301}👩\u{200d}💻");

    assert!(app
        .overlays_probe()
        .search_session()
        .is_some_and(|session| session.query == "e\u{301}👩\u{200d}💻"));
}

fn test_block_record(block_idx: u64, content: &str) -> smelt_store::StoredTranscriptBlock {
    let block = smelt_core::Block::Text {
        content: content.to_string().into(),
    };
    let record = smelt_core::TranscriptBlockRecord {
        content_hash: block.content_hash(),
        block,
        origin: Some(smelt_core::BlockOrigin::History(block_idx as usize)),
        tool_state: None,
        tool_render_revision: 0,
    };
    smelt_transcript::transcript_model::transcript_block_row_with_block_idx(
        block_idx as usize,
        block_idx,
        &record,
    )
    .unwrap()
}

#[test]
fn transcript_search_previews_live_and_enter_confirms_without_moving_again() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('g');
    app.type_char('g');
    let original_row = transcript_row_cursor_row(&app);

    app.type_char('/');
    app.type_text("row 090");
    app.render_silent();

    assert!(app.state().cmdline_open);
    let preview_row = transcript_row_cursor_row(&app);
    assert!(preview_row > original_row);
    let preview = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("live search preview");
    assert_eq!(preview.start.row, preview_row);

    app.press(KeyCode::Enter);
    app.render_silent();
    assert!(!app.state().cmdline_open);
    assert_eq!(transcript_row_cursor_row(&app), preview_row);
}

#[test]
fn transcript_search_escape_and_empty_query_restore_original_anchor() {
    for empty_query in [false, true] {
        let mut app = row_document_transcript_app(100, true);
        app.type_char('2');
        app.type_char('0');
        app.type_char('G');
        app.render_silent();
        let original_row = transcript_row_cursor_row(&app);
        let original_scroll_top = app.transcript_window().scroll_top;

        app.type_char('/');
        app.type_text("row 090");
        app.render_silent();
        assert_ne!(transcript_row_cursor_row(&app), original_row);

        if empty_query {
            for _ in 0.."row 090".len() {
                app.press(KeyCode::Backspace);
            }
            app.render_silent();
            assert!(app.state().cmdline_open);
        } else {
            app.press(KeyCode::Esc);
            app.render_silent();
            assert!(!app.state().cmdline_open);
        }
        assert_eq!(transcript_row_cursor_row(&app), original_row);
        assert_eq!(app.transcript_window().scroll_top, original_scroll_top);
    }
}

#[test]
fn transcript_search_paste_and_history_changes_preview_live() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('g');
    app.type_char('g');
    app.type_char('/');
    app.feed_one(SourceEvent::Term(Event::Paste("row 090".into())));
    app.render_silent();
    let pasted_row = transcript_row_cursor_row(&app);
    assert!(pasted_row > 0);
    app.press(KeyCode::Enter);

    app.type_char('g');
    app.type_char('g');
    app.type_char('/');
    app.press(KeyCode::Up);
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), pasted_row);
    assert!(app.state().cmdline_open);
}

#[test]
fn transcript_search_previews_unloaded_match_before_enter() {
    let mut app = sparse_display_only_search_app();
    app.type_char('G');
    app.type_char('/');
    app.type_text("early needle");

    wait_for_live_search(&mut app);
    assert!(app.state().cmdline_open);
    let matched = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("unloaded live search preview");
    let row = app
        .transcript_rows_and_breaks_range(matched.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(row.contains("early needle"), "previewed row: {row:?}");
}

#[test]
fn transcript_search_no_match_clears_preview_and_restores_original_anchor() {
    let mut app = sparse_display_only_search_app();
    app.type_char('g');
    app.type_char('g');
    app.render_silent();
    let original_row = transcript_row_cursor_row(&app);
    let original_scroll_top = app.transcript_window().scroll_top;

    app.type_char('/');
    app.type_text("tail needle");
    wait_for_live_search(&mut app);
    assert_ne!(transcript_row_cursor_row(&app), original_row);

    for _ in 0.."tail needle".len() {
        app.press(KeyCode::Backspace);
    }
    app.type_text("absent query");
    wait_for_search_query(&mut app, "absent query");
    settle_search(&mut app);

    let session = app
        .overlays_probe()
        .search_session()
        .expect("current no-match search session");
    assert!(session.current_range().is_none());
    assert_eq!(transcript_row_cursor_row(&app), original_row);
    assert_eq!(app.transcript_window().scroll_top, original_scroll_top);
    assert!(app.state().cmdline_open);
}

#[test]
fn transcript_search_no_match_during_window_loads_restores_original_anchor() {
    let mut app = sparse_display_only_search_app();
    app.type_char('g');
    app.type_char('g');
    app.render_silent();
    let original_row = transcript_row_cursor_row(&app);
    let original_scroll_top = app.transcript_window().scroll_top;

    app.type_char('/');
    app.type_text("tail needle");
    wait_for_live_search(&mut app);
    for _ in 0.."tail needle".len() {
        app.press(KeyCode::Backspace);
    }
    // The emptied query restores the original rows, which start loading.
    app.render_unsettled_silent();
    app.type_text("absent query");

    // Hold the window load back so the miss lands while the original rows load.
    let mut held = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app
        .overlays_probe()
        .search_session()
        .is_none_or(|session| session.query != "absent query")
    {
        match app.try_recv_app_event() {
            Some(event @ crate::app::AppEvent::TranscriptWindowLoaded(_)) => held.push(event),
            Some(event) => app.handle_app_event(event),
            None => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no-match search did not complete"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }
    assert!(app.tui.conversation.transcript().window_load_is_pending());

    for event in held {
        app.handle_app_event(event);
    }
    settle_search(&mut app);

    assert!(app.tui.pending_transcript_search.is_none());
    assert_eq!(transcript_row_cursor_row(&app), original_row);
    assert_eq!(app.transcript_window().scroll_top, original_scroll_top);
    assert!(app.state().cmdline_open);
}

#[test]
fn transcript_search_ignores_results_for_an_older_query() {
    let mut app = sparse_display_only_search_app();
    app.type_char('G');
    let stale = pending_search_result(&mut app);
    for _ in "needle".chars() {
        app.press(KeyCode::Backspace);
    }
    app.type_text("early needle");

    app.handle_app_event(stale);
    assert!(app.overlays_probe().search_session().is_none());
    app.press(KeyCode::Enter);
    wait_for_live_search(&mut app);
    let matched = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("latest live search result");
    let row = app
        .transcript_rows_and_breaks_range(matched.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(
        row.contains("early needle"),
        "stale search moved to {row:?}"
    );
}

#[test]
fn transcript_search_session_switch_discards_pending_results() {
    let mut app = sparse_display_only_search_app();
    let stale = pending_search_result(&mut app);
    let previous_id = app.session_snapshot().id.clone();
    let replacement =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());

    app.load_session(replacement);
    assert_ne!(app.session_snapshot().id, previous_id);
    app.handle_app_event(stale);
    assert!(app.overlays_probe().search_session().is_none());
}

#[test]
fn transcript_search_rewind_cancels_pending_results() {
    let mut app = sparse_display_only_search_app();
    let stale = pending_search_result(&mut app);

    app.rewind_to_history_index(Some(100), false);
    app.handle_app_event(stale);
    assert!(app.overlays_probe().search_session().is_none());
}

#[test]
fn transcript_search_session_close_cancels_pending_results() {
    let mut app = sparse_display_only_search_app();
    let stale = pending_search_result(&mut app);
    let previous_id = app.session_snapshot().id.clone();

    app.reset_session();
    assert_ne!(app.session_snapshot().id, previous_id);
    app.handle_app_event(stale);
    assert!(app.overlays_probe().search_session().is_none());
}

#[test]
fn transcript_search_opens_status_input_and_repeats_matches() {
    let mut app = row_document_transcript_app(20, true);
    app.type_char('g');
    app.type_char('g');

    app.type_char('/');
    assert!(app.state().cmdline_open);
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    app.render_silent();

    let first_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    assert_eq!(transcript_row_cursor_row(&app), first_match.start.row);

    app.type_char('n');
    app.render_silent();
    let next_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    assert_eq!(transcript_row_cursor_row(&app), next_match.start.row);
    assert!(next_match.start.row > first_match.start.row);
    app.type_char('N');
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), first_match.start.row);
}

#[test]
fn transcript_search_repeat_reaches_unloaded_sparse_matches() {
    let mut app = sparse_display_only_search_app();
    app.type_char('G');

    app.type_char('/');
    app.type_text("needle");
    app.press(KeyCode::Enter);
    wait_for_live_search(&mut app);

    let tail_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    let tail_row = app
        .transcript_rows_and_breaks_range(tail_match.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(
        tail_row.contains("tail needle"),
        "matched row: {tail_row:?}"
    );

    app.type_char('n');
    app.render_silent();
    let early_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    assert!(early_match.start.row < tail_match.start.row);
    assert_eq!(transcript_row_cursor_row(&app), early_match.start.row);
    let early_row = app
        .transcript_rows_and_breaks_range(early_match.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(
        early_row.contains("early needle"),
        "matched row after repeat: {early_row:?}"
    );
}

#[test]
fn transcript_search_reverse_repeat_reaches_unloaded_sparse_matches() {
    let mut app = sparse_display_only_search_app();
    app.type_char('G');

    app.type_char('/');
    app.type_text("needle");
    app.press(KeyCode::Enter);
    wait_for_live_search(&mut app);
    let tail_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();

    app.type_char('N');
    app.render_silent();
    let early_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    assert!(early_match.start.row < tail_match.start.row);
    assert_eq!(transcript_row_cursor_row(&app), early_match.start.row);
    let early_row = app
        .transcript_rows_and_breaks_range(early_match.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(
        early_row.contains("early needle"),
        "matched row after reverse repeat: {early_row:?}"
    );
}

#[test]
fn transcript_search_reverse_repeat_returns_to_cached_sparse_match() {
    let mut app = sparse_display_only_search_app();
    app.type_char('g');
    app.type_char('g');
    app.render_silent();

    app.type_char('/');
    app.type_text("needle");
    app.press(KeyCode::Enter);
    wait_for_live_search(&mut app);
    let early_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    let early_row = app
        .transcript_rows_and_breaks_range(early_match.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(
        early_row.contains("early needle"),
        "matched row: {early_row:?}"
    );

    app.type_char('n');
    app.render_silent();
    let tail_match = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap();
    assert!(tail_match.start.row > early_match.start.row);
    assert_eq!(transcript_row_cursor_row(&app), tail_match.start.row);

    app.type_char('N');
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), early_match.start.row);
    let row = app
        .transcript_rows_and_breaks_range(early_match.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(
        row.contains("early needle"),
        "cached reverse repeat did not reveal early match: {row:?}"
    );
}

#[test]
fn transcript_search_reverse_repeat_wraps_from_first_match() {
    let mut app = row_document_transcript_app(20, true);
    app.type_char('g');
    app.type_char('g');

    app.type_char('/');
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    app.render_silent();
    let first_row = transcript_row_cursor_row(&app);

    app.type_char('N');
    app.render_silent();
    assert!(transcript_row_cursor_row(&app) > first_row);
    app.type_char('n');
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), first_row);
}

#[test]
fn transcript_search_jump_keeps_match_below_top_overlay() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('G');

    app.type_char('/');
    app.type_text("row 010");
    app.press(KeyCode::Enter);
    app.render_silent();

    let match_row = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap()
        .start
        .row;
    assert_eq!(transcript_row_cursor_row(&app), match_row);
    assert_eq!(app.transcript_window().scroll_top, match_row - 1);

    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), match_row);
    assert_eq!(app.transcript_window().scroll_top, match_row - 1);
}

#[test]
fn transcript_search_jump_keeps_match_above_bottom_overlay() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('g');
    app.type_char('g');

    app.type_char('/');
    app.type_text("row 090");
    app.press(KeyCode::Enter);
    app.render_silent();

    let match_row = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap()
        .start
        .row;
    let viewport_rows = app
        .transcript_window()
        .viewport
        .map(|v| v.rect.height as crate::smelt_edit::RowIndex)
        .unwrap_or(1);
    assert_eq!(transcript_row_cursor_row(&app), match_row);
    assert_eq!(
        app.transcript_window().scroll_top,
        match_row.saturating_sub(viewport_rows.saturating_sub(2))
    );

    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), match_row);
    assert_eq!(
        app.transcript_window().scroll_top,
        match_row.saturating_sub(viewport_rows.saturating_sub(2))
    );
}

#[test]
fn transcript_reveal_api_keeps_cursor_below_top_padding() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('G');

    assert!(app.run_lua("smelt.transcript.win:reveal(11, { top_padding = 1 })"));
    app.render_silent();

    assert_eq!(transcript_row_cursor_row(&app), 10);
    assert_eq!(app.transcript_window().scroll_top, 9);
}

#[test]
fn transcript_reveal_api_keeps_cursor_above_bottom_padding() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('g');
    app.type_char('g');

    assert!(app.run_lua("smelt.transcript.win:reveal(91, { bottom_padding = 1 })"));
    app.render_silent();

    let viewport_rows = app
        .transcript_window()
        .viewport
        .map(|v| v.rect.height as crate::smelt_edit::RowIndex)
        .unwrap_or(1);
    assert_eq!(transcript_row_cursor_row(&app), 90);
    assert_eq!(
        app.transcript_window().scroll_top,
        90u64.saturating_sub(viewport_rows.saturating_sub(2))
    );
}

#[test]
fn transcript_cursor_api_reads_absolute_row_after_scroll() {
    let mut app = row_document_transcript_app(100, true);
    app.type_char('g');
    app.type_char('g');

    assert!(app.run_lua(
        r#"
        smelt.transcript.win:reveal(91)
        _G.transcript_cursor_row = smelt.transcript.win:cursor()
        "#
    ));

    assert_eq!(app.lua_int_global("transcript_cursor_row"), Some(91));
    assert_eq!(
        transcript_row_cursor_row(&app),
        0,
        "physical cursor moved before the transcript projection committed"
    );

    app.render_silent();

    assert_eq!(transcript_row_cursor_row(&app), 90);
}

#[test]
fn transcript_search_highlights_clear_on_nohl_aliases_and_esc() {
    for command in ["nohl", "nohlsearch", "noh", "<Esc>"] {
        let mut app = row_document_transcript_app(20, true);
        start_visible_transcript_search(&mut app);

        if command == "<Esc>" {
            app.press(KeyCode::Esc);
        } else {
            run_cmdline(&mut app, command);
        }
        app.render_silent();

        assert!(
            app.transcript_window().search_ranges.is_empty(),
            "{command} should clear search highlights"
        );
        assert!(app.overlays_probe().search_session().is_none());
    }
}

fn start_visible_transcript_search(app: &mut TestApp) {
    app.type_char('g');
    app.type_char('g');
    app.type_char('/');
    app.type_text("row 000");
    app.press(KeyCode::Enter);
    app.render_silent();

    let win = app.transcript_window();
    assert!(
        !win.search_ranges.is_empty(),
        "submitted search should paint visible matches"
    );
}

fn run_cmdline(app: &mut TestApp, command: &str) {
    app.press(KeyCode::Char(':'));
    app.type_text(command);
    app.press(KeyCode::Enter);
}

#[test]
fn transcript_search_finds_compacted_divider_label() {
    let mut app = searchable_transcript_app();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Compacted {
        summary: "archived earlier turns".into(),
        kept: Vec::new(),
    });
    app.render_silent();

    app.type_char('/');
    app.type_text("compacted");
    app.press(KeyCode::Enter);

    let range = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("compacted divider search match");
    let row = app
        .transcript_rows_and_breaks_range(range.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(row.contains("compacted"), "matched row: {row:?}");
}

#[test]
fn transcript_search_includes_selectable_compacted_separator_chrome() {
    let mut app = searchable_transcript_app();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Compacted {
        summary: "archived earlier turns".into(),
        kept: Vec::new(),
    });
    app.render_silent();

    let row = app
        .transcript_rows_and_breaks_range(0, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(row.contains('─'), "expected separator chrome: {row:?}");

    app.type_char('/');
    app.type_text("─");
    app.press(KeyCode::Enter);

    assert!(app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .is_some());
}

#[test]
fn transcript_search_finds_lua_rendered_collapsed_tool_detail() {
    let mut app = searchable_transcript_app();
    assert!(app.run_lua("require('smelt.plugins.glob')"));
    let mut args = std::collections::HashMap::new();
    args.insert("pattern".to_string(), serde_json::json!("needle"));
    let invocation_id = app.start_tool(
        "glob-call-1".into(),
        "glob".into(),
        protocol::StyledLines::from_plain("**/*.rs"),
        args,
    );
    app.finish_tool(
        invocation_id,
        smelt_transcript::transcript_model::ToolStatus::Ok,
        Some(Box::new(smelt_transcript::transcript_model::ToolOutput {
            content: "src/a.rs\nsrc/b.rs".into(),
            is_error: false,
            metadata: Some(serde_json::json!({
                "display_count": { "value": 12, "unit": "file" }
            })),
            content_fields: Vec::new(),
        })),
        None,
    );
    app.render_silent();

    app.type_char('/');
    app.type_text("12 files");
    app.press(KeyCode::Enter);

    let range = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("collapsed tool detail search match");
    let row = app
        .transcript_rows_and_breaks_range(range.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    assert!(row.contains("12 files"), "matched row: {row:?}");
}

#[test]
fn backward_search_starts_from_previous_match() {
    let mut app = row_document_transcript_app(20, true);
    app.type_char('5');
    app.type_char('G');
    assert_eq!(transcript_row_cursor_row(&app), 4);

    app.press(KeyCode::Char('?'));
    assert!(app.state().cmdline_open);
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    app.render_silent();
    let current_row = app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .unwrap()
        .start
        .row;
    assert_eq!(transcript_row_cursor_row(&app), current_row);

    app.type_char('n');
    app.render_silent();
    assert!(transcript_row_cursor_row(&app) < current_row);
    app.type_char('N');
    app.render_silent();
    assert_eq!(transcript_row_cursor_row(&app), current_row);
}

#[test]
fn overlay_viewer_search_targets_focused_overlay() {
    let mut app = TestApp::builder().with_vim(true).build();
    let leaf =
        app.open_readonly_overlay_fixture(vec!["alpha beta".into(), "gamma delta".into()], None);
    app.render_silent();

    app.type_char('/');
    assert!(app.state().cmdline_open);
    app.type_text("gamma");
    assert_eq!(app.state().cmdline_text, "gamma");
    assert_eq!(
        app.overlays_probe()
            .search_session()
            .map(|s| s.query.clone()),
        Some("gamma".into()),
        "{}",
        app.render_to_frame().text()
    );
    app.press(KeyCode::Enter);
    assert!(!app.state().cmdline_open);

    let win = app.ui_probe().win(leaf).expect("overlay window");
    let buf = app.ui_probe().buf(win.buf).expect("overlay buffer");
    assert_eq!(buf.display_byte_pos(win.cpos()), (1, 0));
    assert_eq!(app.overlays_probe().search_session().unwrap().target, leaf);

    app.render_silent();
    let win = app.ui_probe().win(leaf).expect("overlay window");
    let buf_id = win.buf;
    assert!(
        win.search_ranges().iter().any(|range| range.line == 1),
        "focused overlay search should paint visible matches"
    );

    app.set_window_lines(leaf, vec!["gamma moved".into(), "no match".into()]);
    app.render_silent();
    let win = app.ui_probe().win(leaf).expect("overlay window");
    let ranges = win.search_ranges();
    assert!(
        ranges.iter().any(|range| range.line == 0),
        "search paint should follow live buffer contents"
    );
    assert!(
        !ranges.iter().any(|range| range.line == 1),
        "stale search ranges should not survive buffer rewrites"
    );

    app.set_window_lines(leaf, vec!["gamma first".into(), "gamma second".into()]);
    app.set_window_cursor(leaf, 0);
    app.type_char('n');
    let win = app.ui_probe().win(leaf).expect("overlay window");
    let buf = app.ui_probe().buf(buf_id).expect("overlay buffer");
    assert_eq!(buf.display_byte_pos(win.cpos()), (0, 0));
}

#[test]
fn viewer_search_ignores_non_selectable_spans() {
    let mut app = TestApp::builder().with_vim(true).build();
    let leaf = app.open_readonly_overlay_fixture(vec!["chrome real".into()], Some(6));
    app.render_silent();

    app.type_char('/');
    app.type_text("chrome");
    app.press(KeyCode::Enter);
    assert!(app
        .overlays_probe()
        .search_session()
        .unwrap()
        .current_range()
        .is_none());
    app.render_silent();
    let win = app.ui_probe().win(leaf).expect("overlay window");
    assert!(win.search_ranges().is_empty());

    app.type_char('/');
    app.type_text("real");
    app.press(KeyCode::Enter);
    let session = app.overlays_probe().search_session().unwrap();
    assert_eq!(
        session.current_range().unwrap().start.byte_col,
        "chrome ".len()
    );
    app.render_silent();
    let win = app.ui_probe().win(leaf).expect("overlay window");
    assert!(
        !win.search_ranges().is_empty(),
        "selectable match should paint"
    );
}

fn vim_prompt_app(text: &str) -> TestApp {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    app.type_text(text);
    app.press(KeyCode::Esc);
    app.type_text("gg0");
    app.render_silent();
    app
}

#[test]
fn reloading_during_a_search_restores_the_view_and_releases_the_input() {
    let mut app = vim_prompt_app("before needle after");
    app.type_text("/needle");
    assert_eq!(app.prompt_cpos(), "before ".len());
    app.reload_lua();
    assert_eq!(app.prompt_cpos(), 0);
    assert!(!app.state().cmdline_open);
    assert!(app.overlays_probe().search_session().is_none());
}

#[test]
fn prompt_search_in_vim_normal_mode_jumps_and_repeats() {
    let mut app = vim_prompt_app("alpha one\nbeta\nalpha two\nalpha three");

    app.type_char('/');
    assert!(app.state().cmdline_open);
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_cpos(), 0);
    assert_eq!(
        app.overlays_probe().search_session().unwrap().target,
        crate::app::PROMPT_WIN
    );

    app.type_char('n');
    assert_eq!(app.prompt_cpos(), "alpha one\nbeta\n".len());
    app.type_char('n');
    assert_eq!(app.prompt_cpos(), "alpha one\nbeta\nalpha two\n".len());
    app.type_char('N');
    assert_eq!(app.prompt_cpos(), "alpha one\nbeta\n".len());

    app.render_silent();
    assert!(
        !app.ui_probe()
            .win(crate::app::PROMPT_WIN)
            .unwrap()
            .search_ranges()
            .is_empty(),
        "prompt matches are painted"
    );

    app.press(KeyCode::Esc);
    app.render_silent();
    assert!(app.overlays_probe().search_session().is_none());
    assert_eq!(app.state().vim_mode, VimMode::Normal);
}

#[test]
fn prompt_backward_search_finds_the_previous_match() {
    let mut app = vim_prompt_app("alpha one\nbeta\nalpha two");
    app.type_char('G');

    app.type_char('?');
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    assert_eq!(app.prompt_cpos(), "alpha one\nbeta\n".len());
}

#[test]
fn prompt_slash_and_n_are_text_outside_vim_normal_mode() {
    for vim in [true, false] {
        let mut app = TestApp::builder().with_vim(vim).build();
        app.type_text("a/n?N");
        assert_eq!(app.state().prompt_text, "a/n?N", "vim {vim}");
        assert!(!app.state().cmdline_open, "vim {vim}");
    }
}

#[test]
fn prompt_search_follows_edits_before_repeating() {
    let mut app = vim_prompt_app("alpha one\nbeta\nalpha two");
    app.type_char('/');
    app.type_text("alpha");
    app.press(KeyCode::Enter);
    app.type_char('n');
    let second = "alpha one\nbeta\n".len();
    assert_eq!(app.prompt_cpos(), second);

    // Delete the line holding the current match, then repeat from the new text.
    app.type_text("dd");
    app.type_text("gg");
    app.render_silent();
    app.type_char('N');
    assert_eq!(app.prompt_cpos(), 0);
}

#[test]
fn prompt_star_and_hash_search_the_word_under_the_cursor() {
    let mut app = vim_prompt_app("foo bar\nbaz foo\nqux foo\nfoo");
    app.type_char('*');
    assert_eq!(app.prompt_cpos(), "foo bar\nbaz ".len());
    app.type_char('*');
    assert_eq!(app.prompt_cpos(), "foo bar\nbaz foo\nqux ".len());
    app.type_char('n');
    assert_eq!(app.prompt_cpos(), "foo bar\nbaz foo\nqux foo\n".len());
    app.type_char('#');
    assert_eq!(app.prompt_cpos(), "foo bar\nbaz foo\nqux ".len());
    app.type_char('n');
    assert_eq!(app.prompt_cpos(), "foo bar\nbaz ".len());
    app.type_char('N');
    assert_eq!(app.prompt_cpos(), "foo bar\nbaz foo\nqux ".len());
}

#[test]
fn prompt_star_matches_whole_words_only() {
    let mut app = vim_prompt_app("foo\nfoobar\nbarfoo\nfoo");
    app.type_char('*');
    assert_eq!(app.prompt_cpos(), "foo\nfoobar\nbarfoo\n".len());
    app.type_char('#');
    assert_eq!(app.prompt_cpos(), 0);
}

#[test]
fn prompt_star_uses_the_next_word_when_the_cursor_is_on_a_gap() {
    let mut app = vim_prompt_app("-- foo --\nfoo");
    app.type_char('*');
    assert_eq!(app.prompt_cpos(), "-- foo --\n".len());
}

#[test]
fn transcript_star_jumps_to_the_next_row_with_the_word() {
    let mut app = row_document_transcript_app(20, true);
    app.type_text("gg");
    app.render_silent();
    let first = app.transcript_window().row_cursor.unwrap().row;
    app.type_text("fa;*");
    app.render_silent();
    // The word is "alpha" (the cursor is on the second `a`), found on the next block's row.
    let cursor = app.transcript_window().row_cursor.unwrap();
    assert!(cursor.row > first);
    let lines = transcript_buffer_lines(&app, 400);
    assert!(lines[cursor.row as usize].contains("alpha"));
    assert_eq!(
        cursor.byte_col,
        lines[cursor.row as usize].find("alpha").unwrap()
    );
    app.type_text("#");
    app.render_silent();
    assert_eq!(app.transcript_window().row_cursor.unwrap().row, first);
}

#[test]
fn transcript_star_skips_rows_where_the_word_is_part_of_a_longer_word() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(80, 16);
    for text in ["first alpha", "alphabet soup", "tail alpha"] {
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: text.into(),
        });
    }
    app.render_silent();
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.render_silent();
    let lines = transcript_buffer_lines(&app, 400);
    let first = lines
        .iter()
        .position(|l| l.contains("first alpha"))
        .unwrap();
    let tail = lines.iter().position(|l| l.contains("tail alpha")).unwrap();
    let alphabet = lines.iter().position(|l| l.contains("alphabet")).unwrap();
    app.type_text("w*");
    app.render_silent();
    let row = app.transcript_window().row_cursor.unwrap().row as usize;
    assert_eq!(row, tail);
    assert_ne!(row, alphabet);
    app.type_text("#");
    app.render_silent();
    assert_eq!(
        app.transcript_window().row_cursor.unwrap().row as usize,
        first
    );
}

/// Typing a query in a large plain-buffer viewer: the time of each key when
/// the first match is far from the cursor, and when nothing matches.
#[test]
#[ignore = "timed benchmark: cargo xtask bench viewer-search"]
fn viewer_search_benchmark() {
    let mut lines: Vec<String> = (0..300_000)
        .map(|i| format!("    let value_{i} = compute({i}, \"payload\"); // line {i}"))
        .collect();
    lines[290_000] = "fn far_target() {}".into();
    let mut app = TestApp::builder().with_vim(true).build();
    app.open_readonly_overlay_fixture(lines, None);
    app.render_silent();
    for (label, query) in [("far", "far_target"), ("miss", "no_such_text")] {
        let mut keys = Vec::new();
        app.type_text("gg");
        app.type_char('/');
        for ch in query.chars() {
            let key = std::time::Instant::now();
            app.type_char(ch);
            app.render_unchecked();
            keys.push(key.elapsed());
        }
        app.press(KeyCode::Esc);
        smelt_test_support::bench::record_durations("viewer-search", label, "key", &keys);
    }
}

#[test]
fn transcript_search_keeps_top_pill_on_the_viewport_top_message() {
    let mut app = user_answer_transcript_app(40, 6);
    app.type_char('g');
    app.type_char('g');
    app.render_silent();

    app.type_char('/');
    let query = "answer 020 line 5";
    for end in 1..=query.len() {
        app.type_char(query.as_bytes()[end - 1] as char);
        wait_for_search_query(&mut app, &query[..end]);
        app.render_silent();
        let preview = top_scroll_pill_label(&app);
        app.render_silent();
        assert_eq!(
            preview,
            top_scroll_pill_label(&app),
            "top pill switched messages after previewing {:?}: {:?}",
            &query[..end],
            transcript_viewport_lines(&app)
        );
    }

    app.press(KeyCode::Enter);
    app.render_silent();
    let lines = transcript_viewport_lines(&app);
    assert_eq!(
        lines.get(1).map(|line| line.trim()),
        Some("user target 020")
    );
    assert_eq!(
        top_scroll_pill_label(&app).as_deref(),
        Some("user target 019"),
        "top pill followed the match instead of the viewport top: {lines:?}"
    );
    app.render_silent();
    assert_eq!(
        top_scroll_pill_label(&app).as_deref(),
        Some("user target 019")
    );
}

/// Index of the needle block on the current search match's row.
fn current_needle(app: &mut TestApp) -> u64 {
    let range = app
        .overlays_probe()
        .search_session()
        .and_then(|session| session.current_range())
        .expect("a current match");
    let row = app
        .transcript_rows_and_breaks_range(range.start.row, 1)
        .into_text_rows()
        .pop()
        .unwrap_or_default();
    row.split("needle ")
        .nth(1)
        .and_then(|rest| rest.get(..3))
        .and_then(|digits| digits.parse().ok())
        .unwrap_or_else(|| panic!("match row without a needle: {row:?}"))
}

/// A sparse session whose every block holds one numbered needle, searched
/// from the tail so the search starts at the newest block.
fn every_block_matches_app(count: u64) -> TestApp {
    let mut app = sparse_search_app(count, |idx| format!("needle {idx:03}"));
    app.type_char('G');
    app.type_char('?');
    app.type_text("needle");
    app.press(KeyCode::Enter);
    wait_for_live_search(&mut app);
    settle_search(&mut app);
    app
}

#[test]
fn transcript_search_repeats_visit_every_sparse_match_in_order_and_wrap() {
    const COUNT: u64 = 200;
    for (key, step) in [('N', 1), ('n', COUNT - 1)] {
        let mut app = every_block_matches_app(COUNT);
        let mut expected = current_needle(&mut app);
        assert_eq!(expected, COUNT - 1, "? starts at the newest match");
        for press in 0..COUNT + 3 {
            app.type_char(key);
            settle_search(&mut app);
            expected = (expected + step) % COUNT;
            assert_eq!(current_needle(&mut app), expected, "{key} press {press}");
        }
    }
}

#[test]
fn transcript_search_star_skips_current_word_when_another_load_is_pending() {
    let mut app = sparse_search_app(1000, |idx| match idx {
        20 => "distant".into(),
        998 | 999 => format!("needle {idx:03}"),
        _ => format!("block {idx}"),
    });
    app.type_char('G');
    app.type_char('0');
    app.tui.submit_search(
        crate::app::TRANSCRIPT_WIN,
        crate::app::search::SearchDirection::Forward,
        "distant".into(),
    );
    assert!(app.tui.conversation.transcript().window_load_is_pending());
    app.type_unsettled("*");
    settle_search(&mut app);
    assert_eq!(current_needle(&mut app), 998);
}

#[test]
fn transcript_search_queues_reverse_after_the_first_unloaded_match() {
    let mut app = sparse_search_app(1000, |idx| match idx {
        20 | 21 => format!("needle {idx:03}"),
        _ => format!("block {idx}"),
    });
    app.type_char('G');
    app.tui.submit_search(
        crate::app::TRANSCRIPT_WIN,
        crate::app::search::SearchDirection::Forward,
        "needle".into(),
    );
    assert!(app.tui.conversation.transcript().window_load_is_pending());
    app.type_unsettled("N");
    settle_search(&mut app);
    assert_eq!(current_needle(&mut app), 21);
}

#[test]
fn transcript_search_repeats_pressed_during_window_loads_each_move_one_match() {
    const COUNT: u64 = 1000;
    let mut app = every_block_matches_app(COUNT);
    let mut expected = COUNT - 1;
    let mut waited_on_load = false;
    while expected >= 5 {
        for _ in 0..5 {
            app.type_unsettled("n");
            waited_on_load |= app.tui.conversation.transcript().window_load_is_pending();
        }
        expected -= 5;
        settle_search(&mut app);
        assert_eq!(current_needle(&mut app), expected);
    }
    assert!(waited_on_load, "the walk never waited on a window load");
}

/// The transcript rows that a forward and a backward search for `query` from
/// where the view is land on.
fn transcript_search_rows(app: &mut TestApp, query: &str) -> Vec<Option<String>> {
    [
        crate::app::search::SearchDirection::Forward,
        crate::app::search::SearchDirection::Backward,
    ]
    .into_iter()
    .map(|direction| {
        app.submit_search(crate::app::TRANSCRIPT_WIN, direction, query.to_string());
        app.render_silent();
        let row = app
            .overlays_probe()
            .search_session()
            .and_then(|session| session.current_range())?
            .start
            .row;
        app.transcript_rows_and_breaks_range(row, 1)
            .into_text_rows()
            .pop()
    })
    .collect()
}

#[test]
fn unsaved_transcript_search_finds_rendered_text_and_blocks_never_saved() {
    use smelt_transcript::transcript_model::Block;

    let mut app = searchable_transcript_app();
    app.push_transcript_block(Block::Text {
        content: "the angle $\\alpha$ is small".into(),
    });
    for index in 0..40 {
        app.push_transcript_block(Block::Text {
            content: format!("filler {index}").into(),
        });
    }
    app.push_transcript_block(Block::CompactionPreview {
        summary: "recap in progress".into(),
    });
    app.render_silent();

    for (query, expected) in [("α", "the angle α"), ("recap", "recap in progress")] {
        for row in transcript_search_rows(&mut app, query) {
            let row = row.unwrap_or_else(|| panic!("no match for {query:?}"));
            assert!(row.contains(expected), "{query:?} matched {row:?}");
        }
    }
    assert_eq!(
        transcript_search_rows(&mut app, "absent words"),
        [None, None]
    );
}

#[test]
fn transcript_search_without_a_readable_store_finds_the_loaded_blocks() {
    let mut app = sparse_search_app(1000, |idx| match idx {
        20 => "early needle".to_string(),
        990 => "loaded needle".to_string(),
        _ => format!("block {idx}"),
    });
    let store = app.core_probe().sessions.store().clone();
    let session_id = app.session_snapshot().id.clone();
    let database = store.database_path();
    std::fs::remove_file(&database).unwrap();
    std::fs::create_dir(&database).unwrap();
    assert!(store.reader(&session_id).is_err());

    for row in transcript_search_rows(&mut app, "needle") {
        let row = row.expect("the loaded block matches");
        assert!(row.contains("loaded needle"), "matched {row:?}");
    }

    app.type_char('/');
    app.type_text("loaded nee");
    wait_for_live_search(&mut app);
}
