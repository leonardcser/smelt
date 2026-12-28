use super::transcript_scroll::assert_painted_scrollbar_drag_follows_pointer;
use super::*;
use smelt_control::SessionChange;
use smelt_edit::RowIndex;

#[test]
fn display_only_resume_sets_resume_hint_state() {
    let mut app = TestApp::builder().build();
    let session =
        smelt_session::Session::new(app.core_probe().env.pid(), app.core_probe().env.cwd());
    let session_id = session.id.clone();
    app.load_session(session);

    assert!(app.session_snapshot().history.is_empty());
    assert_eq!(
        app.session
            .conversation
            .document()
            .history()
            .store()
            .map(|store| store.session_id.as_str()),
        Some(session_id.as_str())
    );
    let resume = app.session.resume_argv().expect("resumable session");
    assert_eq!(resume[1..], ["--resume".to_string(), session_id.clone()]);
}

#[test]
fn a_new_session_that_does_not_start_leaves_the_user_in_the_one_before() {
    let mut app = TestApp::builder().build();
    app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
        content: "said before".into(),
    });
    app.sync();
    let before = app.session.conversation.id().to_owned();

    app.fail_to_start_over("no such directory");

    assert!(!app.tui.quit_is_pending());
    assert_eq!(app.tui.viewer().unwrap().session_id(), before);
    app.render_silent();
    let screen = app.render_to_frame().text();
    assert!(screen.contains("said before"), "{screen}");
    let error = "cannot open the session: no such directory";
    assert!(screen.contains(error), "{screen}");
}

#[test]
fn a_new_session_shows_what_the_user_chose_before_it_runs() {
    let mut app = TestApp::builder().build();
    app.set_mode(protocol::AgentMode::parse("plan").unwrap());
    app.sync();
    let cwd = app.tui.viewer().unwrap().cwd().unwrap().to_owned();
    let shown = |app: &TestApp| {
        let status = app.tui.session_status();
        let model = status.active_model.map(|model| model.key);
        (status.mode, status.reasoning, model, status.fast_mode)
    };
    let before = shown(&app);
    assert_eq!(before.0, "plan");

    // The second one comes before the first one runs.
    for _ in 0..2 {
        app.tui.show_new_session().expect("start over");
        assert!(app.tui.viewer().unwrap().status().is_none());
        assert_eq!(shown(&app), before);
        assert_eq!(app.tui.viewer().unwrap().cwd(), Some(&*cwd));
    }
    app.sync();
    assert_eq!(shown(&app), before);
}

#[test]
fn a_new_session_gets_fast_mode_only_if_its_model_has_it() {
    for supported in [true, false] {
        let mut app = TestApp::builder().build();
        app.configure_active_model_fast_mode("codex", supported);
        app.set_fast_mode(true);
        app.tui.show_new_session().expect("start over");
        let changes = app.tui.viewer().unwrap().changes();
        let fast_mode = changes.into_iter().find_map(|change| match change {
            SessionChange::SetFastMode { enabled } => Some(enabled),
            _ => None,
        });
        assert_eq!(fast_mode, supported.then_some(true));
    }
}

fn assert_resume_preview_is_visible(
    preview: &MaterializedWindowSnapshot,
    stage: impl std::fmt::Display,
) {
    let materialized = preview.rows.materialized_range();
    let visible_end = preview
        .scroll_top
        .saturating_add(u64::from(preview.viewport.rect.height))
        .min(preview.rows.total_rows);
    assert!(
        materialized.start <= preview.scroll_top && materialized.end >= visible_end,
        "resume preview lost viewport coverage at {stage}: materialized={materialized:?}, viewport={}..{visible_end}, lines={:?}",
        preview.scroll_top,
        preview.lines,
    );
    assert!(
        preview.rows.materialized_rows
            <= u64::from(preview.viewport.rect.height.max(1)).saturating_mul(2),
        "resume preview materialized an unbounded row range at {stage}: {:?}",
        preview.rows,
    );
    assert!(
        preview.lines.iter().any(|line| !line.trim().is_empty()),
        "resume preview became blank at {stage}: {:?}",
        preview.lines,
    );
}

fn open_long_resume_preview(guard: &TestEnvironmentGuard) -> TestApp {
    open_resume_preview_of(guard, 180)
}

/// The preview of a session whose tool calls each put out `words` times a few
/// words.
fn open_resume_preview_of(guard: &TestEnvironmentGuard, words: usize) -> TestApp {
    {
        let mut app = TestApp::builder().build_with_test_home_guard(guard);
        app.push_transcript_block(smelt_transcript::transcript_model::Block::User {
            text: "resume preview regression".into(),
            image_labels: Vec::new(),
            command: false,
            sent_at_ms: None,
        });
        for index in 0..80 {
            let call_id = format!("resume-preview-tool-{index}");
            let invocation_id = app.start_tool(
                call_id,
                "bash".into(),
                protocol::StyledLines::from_plain(format!("printf tool-{index}")),
                std::collections::HashMap::new(),
            );
            app.finish_tool(
                invocation_id,
                smelt_transcript::transcript_model::ToolStatus::Ok,
                Some(Box::new(smelt_transcript::transcript_model::ToolOutput {
                    content: format!("tool-{index} output ").repeat(words).into(),
                    is_error: false,
                    metadata: None,
                    content_fields: Vec::new(),
                })),
                None,
            );
        }
        app.save_session_and_flush();
    }

    let mut app = TestApp::builder().build_without_test_home_reset(guard);
    app.set_terminal_size(120, 32);
    // Each call keeps its own rows, so the preview is long.
    assert!(app.run_lua("smelt.settings.transcript.view.groups = { execute = false }"));

    assert!(app.run_lua(r#"smelt.cmd.run("resume")"#));
    app.wait_for_lua_dialog();
    app.settle_lua();
    app.render_silent();
    app.feed_one(SourceEvent::Tick(50));
    app.tick_timers();
    app.settle_lua();
    app.render_silent();
    assert!(app.state().active_modal.is_some());
    app
}

#[test]
fn resume_matches_individual_fields_and_keeps_navigation_during_search() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 18);
    app.tui
        .run_bundled_lua(
            r#"
        smelt.sessions.list = function()
          local function row(id, title, worktree, time)
            return { id = id, title = title, worktree = worktree, created_at_ms = time,
              updated_at_ms = time, project = { name = 'app', root = '/app', current = true } }
          end
          return {row('a', 'redwood two', 'newer', 3), row('b', 'redwood one', 'older', 2),
                  row('c', 'red only', 'wood', 1)}
        end
        smelt.sessions.search = function(q)
          if q == 'redw' then smelt.task.external(function(id) waiting = id end) end
          return {}
        end
        smelt.cmd.run('resume')
        "#,
        )
        .unwrap();
    app.wait_for_lua_dialog();
    let frame = |app: &mut TestApp| {
        app.settle_lua();
        app.render_to_frame().text()
    };
    let header = |app: &mut TestApp| frame(app).lines().next().unwrap().to_owned();
    assert!(header(&mut app).contains("newer"));
    app.press(KeyCode::Up);
    app.press_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    assert!(header(&mut app).contains("older"));
    app.type_text("red");
    let results = frame(&mut app);
    assert!(
        results.lines().next().unwrap().contains("newer"),
        "{results}"
    );
    assert!(results.contains("red only"), "{results}");

    app.type_text("w");
    app.settle_lua();
    app.press(KeyCode::Up);
    app.run_lua_result("smelt.task.resume(assert(waiting), true)")
        .unwrap();
    let results = frame(&mut app);
    assert!(
        results.lines().next().unwrap().contains("older"),
        "{results}"
    );
    // "redw" cannot borrow the 'w' from the worktree name.
    assert!(!results.contains("red only"), "{results}");
}

#[test]
fn resume_custom_rows_preserve_delete_confirmation() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(96, 18);
    app.run_lua_result(
        r#"
        smelt.sessions.list = function()
          return {{id = 'a', title = 'original', worktree = 'branch', created_at_ms = 1,
                   updated_at_ms = 1, project = {name = 'app', root = '/app', current = true}}}
        end
        smelt.extend('list.resume', 'test.compact', function(next, session, width)
          local fields = {}
          for _, cell in ipairs(next(session, width).cells) do fields[cell.name] = cell end
          assert(not fields.title.style)
          assert(fields.worktree.style.fg ~= 'Comment')
          return {text = 'compact ' .. session.id}
        end)
        smelt.cmd.run('resume')
        "#,
    )
    .unwrap();
    app.wait_for_lua_dialog();
    assert!(app.render_to_frame().text().contains("compact a"));
    app.press_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let frame = app.render_to_frame().text();
    assert!(frame.contains("delete original?"), "{frame}");
}

#[test]
fn resume_places_the_best_match_next_to_the_input() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(40, 20);
    app.tui.run_bundled_lua(
        r#"
        smelt.sessions.list = function()
          local rows = {
            { title = 'Noise', subtitle = 'read some more', slug = 'rsm-other' },
            { title = 'Reply' },
            { title = 'Prompt' },
            { title = 'A title with the important part at the end: Resume' },
            { title = 'New rsm fix' },
            { title = 'Old rsm fix' },
            { title = 'Named branch', worktree = 'rsm' },
          }
          for i, row in ipairs(rows) do
            row.id, row.created_at_ms, row.updated_at_ms = row.title, i, 10 - i
            row.project = { name = 'app', root = '/app', current = true }
          end
          return rows
        end
        smelt.sessions.search = function()
          return { { id = 'Reply', history_index = 2 }, { id = 'Prompt', history_index = 1, user_match = true },
                   { id = 'Old rsm fix', history_index = 3 } }
        end
        smelt.cmd.run('resume')
        "#,
    ).unwrap();
    app.wait_for_lua_dialog();
    app.type_text("rsm");
    app.settle_lua();
    let frame = app.render_to_frame();
    let text = frame.text();
    assert!(text.lines().next().unwrap().contains("rsm"), "{text}");
    assert!(!text.contains("Noise"), "{text}");
    let mut lines = text.lines().rev();
    for label in [
        "Named branch",
        "New rsm fix",
        "Old rsm fix",
        "Resume",
        "Prompt",
        "Reply",
    ] {
        assert!(lines.any(|line| line.contains(label)), "{label}: {text}");
    }
    let row = frame
        .rows
        .iter()
        .position(|line| line.contains("Resume"))
        .unwrap();
    let col = frame.rows[row]
        .split_once("Resume")
        .unwrap()
        .0
        .chars()
        .count();
    assert!(frame.styles[row][col..col + 6].iter().all(|s| s.bold));
    assert!(!frame.styles[row][col + 7].bold);
}

pub(super) fn wait_for_resume_text(app: &mut TestApp, needle: &str) -> smelt_edit::SnapshotFrame {
    let deadline = smelt_test_support::wait::deadline();
    loop {
        app.settle_lua();
        let frame = app.render_to_frame();
        if frame.text().contains(needle) {
            return frame;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "missing {needle}:\n{}",
            frame.text()
        );
        std::thread::yield_now();
    }
}

#[test]
fn resume_filter_finds_sessions_by_saved_conversation_text() {
    let guard = test_home_guard();
    drop(TestApp::builder().build_with_test_home_guard(&guard));
    let sessions = smelt_session::SessionStorage::in_state_dir();
    for (id, title, reply) in [
        ('a', "first", "the quokka lives on Rottnest"),
        ('b', "second", "nothing to see"),
    ] {
        let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
        session.id = id.to_string().repeat(64);
        session.title = Some(title.into());
        session.history = vec![
            protocol::HistoryItem::user(protocol::Content::text("tell me")),
            protocol::HistoryItem::assistant(protocol::AssistantStep::terminal(
                Some(protocol::Content::text(reply)),
                None,
                Vec::new(),
            )),
        ];
        sessions.save(&session).expect("save searchable session");
    }

    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    assert!(app.run_lua(r#"smelt.cmd.run("resume")"#));
    app.wait_for_lua_dialog();
    wait_for_resume_text(&mut app, "second");
    app.run_lua_result(
        r#"
        smelt.spawn(function()
          local result = table.pack(smelt.sessions.search("QUOKKA"))
          search_ok = result.n == 2 and result[2] == nil and #result[1] == 1
            and result[1][1].id == string.rep("a", 64)
            and result[1][1].history_index == 2 and result[1][1].user_match == false
        end)
    "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result("assert(search_ok)").unwrap();
    app.type_text("QUOKKA");
    let frame = wait_for_resume_text(&mut app, "the quokka lives");
    assert!(frame.text().contains("first"));
    assert!(!frame.text().contains("second"));
}

#[test]
fn resume_previews_latest_conversation_match_and_returns_to_tail() {
    let guard = test_home_guard();
    drop(TestApp::builder().build_with_test_home_guard(&guard));
    let sessions = smelt_session::SessionStorage::in_state_dir();
    let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
    session.title = Some("Parser project".into());
    let mut transcript = smelt_transcript::content::transcript::Transcript::new();
    for idx in 0..300 {
        let text = match idx {
            0 => "initial parser report".to_owned(),
            112 => "new parser result".to_owned(),
            _ => format!("conversation item {idx}"),
        };
        session
            .history
            .push(protocol::HistoryItem::user(protocol::Content::text(
                text.clone(),
            )));
        transcript.push_with_origin(
            smelt_core::Block::User {
                text,
                image_labels: Vec::new(),
                command: false,
                sent_at_ms: None,
            },
            smelt_core::BlockOrigin::History(idx),
        );
    }
    crate::session_fixtures::save_session(&sessions, &session, &transcript.history.block_records());
    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    app.run_lua_result("smelt.cmd.run('resume')").unwrap();
    app.wait_for_lua_dialog();
    wait_for_resume_text(&mut app, "conversation item 299");
    app.type_text("parser");
    let frame = wait_for_resume_text(&mut app, "new parser result");
    assert!(!frame.text().contains("initial parser report"));
    for (text, offset) in [("new parser result", 4), ("Parser project", 0)] {
        let row = frame
            .rows
            .iter()
            .position(|row| row.contains(text))
            .unwrap();
        let (prefix, _) = frame.rows[row].split_once(text).unwrap();
        let col = prefix.chars().count() + offset;
        assert_ne!(
            frame.styles[row][col],
            frame.styles[row][col + 6],
            "{text}: {}",
            frame.text()
        );
    }
    app.type_text(" report");
    wait_for_resume_text(&mut app, "initial parser report");
    for _ in "parser report".chars() {
        app.press(KeyCode::Backspace);
    }
    wait_for_resume_text(&mut app, "conversation item 299");
}

#[test]
fn resume_previews_a_session_saved_without_transcript_records() {
    let guard = test_home_guard();
    drop(TestApp::builder().build_with_test_home_guard(&guard));
    let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
    for text in ["headless prompt", "headless follow-up"] {
        session
            .history
            .push(protocol::HistoryItem::user(protocol::Content::text(text)));
    }
    smelt_session::SessionStorage::in_state_dir()
        .save(&session)
        .unwrap();
    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    app.run_lua_result("smelt.cmd.run('resume')").unwrap();
    app.wait_for_lua_dialog();
    let frame = wait_for_resume_text(&mut app, "headless follow-up");
    assert!(frame.text().contains("headless prompt"));
}

/// A headless run saves no records, so the preview and the opened session both
/// word its tool calls with the plugins of this app.
#[test]
fn tool_summaries_of_a_session_without_records_can_read_it() {
    let guard = test_home_guard();
    drop(TestApp::builder().build_with_test_home_guard(&guard));
    let mut session = smelt_session::Session::new(1, std::path::PathBuf::from("/tmp"));
    session.history = vec![
        protocol::HistoryItem::user(protocol::Content::text("headless prompt")),
        protocol::HistoryItem::Assistant(protocol::AssistantStep {
            content: None,
            reasoning: None,
            reasoning_blocks: Vec::new(),
            invocations: vec![protocol::ToolInvocation {
                call_id: "call".into(),
                name: "measure".into(),
                arguments: "{}".into(),
                result: protocol::ToolOutcome::new("ok".into(), false, None),
                elapsed_ms: Some(1),
                called_at_ms: None,
                provider: None,
            }],
        }),
    ];
    smelt_session::SessionStorage::in_state_dir()
        .save(&session)
        .unwrap();
    let mut app = TestApp::builder()
        .with_init_source(
            r#"smelt.transcript.register_tool("measure", {
                summary = function() return "session " .. smelt.session.id() end,
            })"#,
        )
        .build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    app.run_lua_result("smelt.cmd.run('resume')").unwrap();
    app.wait_for_lua_dialog();
    wait_for_resume_text(&mut app, "session ");
    app.press(KeyCode::Enter);
    app.settle_lua();
    app.wait_for_session_lifecycle();
    let screen = app.render_to_frame().text();
    assert!(screen.contains("session "), "{screen}");
}

#[test]
fn resume_overlay_scrolls_the_preview_across_a_long_session() {
    let guard = test_home_guard();
    let mut app = open_long_resume_preview(&guard);
    let preview = app
        .materialized_window_containing("tool-79")
        .expect("resume preview should materialize the saved tail");
    assert!(
        preview
            .lines
            .iter()
            .all(|line| !line.contains("session preview unavailable")),
        "resume preview rendered the read failure placeholder"
    );
    assert_resume_preview_is_visible(&preview, "initial tail");

    let preview_win = preview.win;
    let pointer_column = preview.viewport.rect.x.saturating_add(2);
    let pointer_row = preview.viewport.rect.y.saturating_add(2);
    let initial_scroll_top = preview.scroll_top;
    app.mouse(
        crossterm::event::MouseEventKind::ScrollUp,
        (pointer_column, pointer_row),
    );
    for step in 0..39 {
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollUp,
                column: pointer_column,
                row: pointer_row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        )));
        app.settle_lua();

        let scrolling = app
            .materialized_window(preview_win)
            .expect("resume preview window should remain materialized while scrolling");
        assert_resume_preview_is_visible(&scrolling, format_args!("wheel-up step {step}"));

        app.render_silent();
    }

    let scrolled = app
        .materialized_window(preview_win)
        .expect("resume preview should remain materialized after scrolling");
    assert!(
        scrolled.scroll_top < initial_scroll_top,
        "resume preview did not move upward: initial={initial_scroll_top}, final={}",
        scrolled.scroll_top,
    );

    for step in 0..60 {
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: pointer_column,
                row: pointer_row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        )));
        app.settle_lua();
        let scrolling = app
            .materialized_window(preview_win)
            .expect("resume preview window should remain materialized while returning to tail");
        assert_resume_preview_is_visible(&scrolling, format_args!("wheel-down step {step}"));
        app.render_silent();
    }
    let returned_to_tail = app
        .materialized_window(preview_win)
        .expect("resume preview should remain materialized at the tail");
    assert!(
        returned_to_tail
            .scroll_top
            .saturating_add(u64::from(returned_to_tail.viewport.rect.height))
            >= returned_to_tail.rows.total_rows,
        "resume preview did not return to its tail: scroll={}, height={}, total={}",
        returned_to_tail.scroll_top,
        returned_to_tail.viewport.rect.height,
        returned_to_tail.rows.total_rows,
    );

    let scrollbar_column = returned_to_tail
        .viewport
        .rect
        .x
        .saturating_add(returned_to_tail.viewport.rect.width.saturating_sub(1));
    for kind in [
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind,
                column: scrollbar_column,
                row: returned_to_tail.viewport.rect.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        )));
        app.settle_lua();
    }
    app.render_silent();
    let sought_to_top = app
        .materialized_window(preview_win)
        .expect("resume preview should materialize after a scrollbar seek");
    assert!(
        sought_to_top.scroll_top < scrolled.scroll_top,
        "resume preview scrollbar did not seek upward: wheel={}, scrollbar={}",
        scrolled.scroll_top,
        sought_to_top.scroll_top,
    );
    assert_resume_preview_is_visible(&sought_to_top, "scrollbar seek");
}

#[test]
fn resume_preview_shows_either_end_without_the_part_between() {
    use smelt_edit::{DocumentCommand, Motion};
    let guard = test_home_guard();
    let mut app = open_resume_preview_of(&guard, 1_800);
    let preview = app
        .materialized_window_containing("tool-79")
        .expect("the end of the saved session");
    for (motion, shows) in [
        (Motion::BufferStart, "resume preview regression"),
        (Motion::BufferEnd, "tool-79"),
        (Motion::BufferStart, "resume preview regression"),
    ] {
        let command = DocumentCommand::moving(motion);
        assert!(app.tui.command_waits(preview.win, command, None));
        app.wait_until("the other end", |app| !app.tui.transcript.seek.is_waiting());
        app.render_silent();
        assert!(app.materialized_window_containing(shows).is_some());
        let held = app.tui.session_preview_records();
        assert!(held < 80, "the preview holds {held} records");
    }
}

#[test]
fn a_selection_made_while_a_preview_reads_another_place_keeps_its_entries() {
    use smelt_edit::{DocumentCommand, Motion};
    let guard = test_home_guard();
    let mut app = open_resume_preview_of(&guard, 1_800);
    let preview = app
        .materialized_window_containing("tool-79")
        .expect("the end of the saved session")
        .win;
    let read = app.tui.hold_next_session_preview_read();
    let start = DocumentCommand::moving(Motion::BufferStart);
    assert!(app.tui.command_waits(preview, start, None));
    let window = app.tui.ui.win_mut(preview).unwrap();
    let mut selected = window.document_view_state();
    selected.selection_anchor = Some(selected.cursor);
    window.set_document_view_state(selected);
    assert!(window.selection_active());

    drop(read);
    app.wait_until("the start", |app| !app.tui.transcript.seek.is_waiting());
    let held = app.tui.session_preview_records();
    assert!(held > 80, "the preview holds {held} records");
}

#[test]
fn resume_preview_goes_to_a_part_of_the_whole_session() {
    use smelt_edit::{DocumentCommand, Motion};
    let guard = test_home_guard();
    let mut app = open_resume_preview_of(&guard, 1_800);
    let preview = app
        .materialized_window_containing("tool-79")
        .expect("the end of the saved session");
    let half = DocumentCommand::Move {
        motion: Motion::MatchBracket,
        count: Some(50),
    };
    assert!(app.tui.command_waits(preview.win, half, None));
    app.wait_until("the middle", |app| !app.tui.transcript.seek.is_waiting());
    app.render_silent();
    assert!(app.materialized_window_containing("tool-39").is_some());
    assert!(app.materialized_window_containing("tool-79").is_none());
}

#[test]
fn resume_preview_scrollbar_drag_moves_thumb_with_pointer() {
    let guard = test_home_guard();
    let mut app = open_long_resume_preview(&guard);
    let preview = app
        .materialized_window_containing("tool-79")
        .expect("resume preview should materialize the saved tail");
    let rect = preview.viewport.rect;
    let bar = preview
        .viewport
        .scrollbar
        .expect("resume preview scrollbar");
    assert_painted_scrollbar_drag_follows_pointer(&mut app, rect, bar, preview.scroll_top);
}

#[test]
fn resume_preview_keeps_the_newest_rows_while_the_dialog_resizes() {
    use crossterm::event::{MouseButton::Left, MouseEventKind};
    let guard = test_home_guard();
    let mut app = open_long_resume_preview(&guard);
    let preview = |app: &mut TestApp| {
        app.settle_lua();
        app.render_silent();
        app.materialized_window_containing("tool-")
            .expect("resume preview")
    };
    let distance = |window: &crate::app::test_harness::MaterializedWindowSnapshot| {
        window.viewport.total_rows - window.scroll_top - RowIndex::from(window.viewport.rect.height)
    };
    let full = preview(&mut app);
    assert_eq!(distance(&full), 0);

    // Drag the header rule down, then part of the way back.
    app.mouse(MouseEventKind::Down(Left), (60, 0));
    for row in [10, 4] {
        app.mouse(MouseEventKind::Drag(Left), (60, row));
        let resized = preview(&mut app);
        assert!(resized.viewport.rect.height < full.viewport.rect.height);
        assert_eq!(distance(&resized), 0, "header on row {row}");
    }
    app.mouse(MouseEventKind::Up(Left), (60, 4));

    // Once scrolled back, a resize keeps the rows being read.
    let rect = preview(&mut app).viewport.rect;
    for _ in 0..4 {
        app.mouse(MouseEventKind::ScrollUp, (rect.x + 5, rect.y + 5));
    }
    let scrolled = preview(&mut app);
    assert!(distance(&scrolled) > 0);
    app.mouse(MouseEventKind::Down(Left), (60, 4));
    app.mouse(MouseEventKind::Drag(Left), (60, 8));
    app.mouse(MouseEventKind::Up(Left), (60, 8));
    assert_eq!(preview(&mut app).scroll_top, scrolled.scroll_top);
}

#[test]
fn resume_preview_stays_blank_until_a_slow_load_says_loading() {
    let guard = test_home_guard();
    {
        let mut app = TestApp::builder().build_with_test_home_guard(&guard);
        app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
            content: "slow preview fixture".into(),
        });
        app.save_session_and_flush();
    }

    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    let _held = app.tui.hold_next_session_preview_read();
    assert!(app.run_lua(r#"smelt.cmd.run("resume")"#));
    // Rendering would wait for the load, so the checks read the buffers.
    app.wait_for_lua_dialog();
    app.settle_lua();
    assert!(app.window_lines_containing("loading").is_none());

    app.feed_one(SourceEvent::Tick(200));
    app.tick_timers();
    app.settle_lua();
    let preview = app
        .window_lines_containing("loading")
        .expect("a slow resume preview should say it is loading");
    assert_eq!(preview, ["  loading"]);

    app.type_text("absent");
    let deadline = smelt_test_support::wait::deadline();
    while app.tui.session_preview.is_reading() {
        app.settle_lua();
        assert!(
            std::time::Instant::now() < deadline,
            "empty results should cancel pending preview"
        );
        std::thread::yield_now();
    }
    assert!(app.window_lines_containing("loading").is_none());
}

#[test]
fn resume_overlay_reports_unreadable_preview_without_panicking() {
    let guard = test_home_guard();
    {
        let mut app = TestApp::builder().build_with_test_home_guard(&guard);
        for index in 0..80 {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("corrupt preview fixture {index}").into(),
            });
        }
        app.save_session_and_flush();
    }

    let sessions = smelt_session::SessionStorage::in_state_dir();
    let db = rusqlite::Connection::open(sessions.store().database_path())
        .expect("open preview fixture database");
    db.execute(
        "UPDATE transcript SET payload = zeroblob(length(payload))
         WHERE idx = (SELECT max(idx) FROM transcript)",
        [],
    )
    .expect("corrupt preview fixture body");
    drop(db);

    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    assert!(app.run_lua(r#"smelt.cmd.run("resume")"#));
    app.wait_for_lua_dialog();
    app.settle_lua();
    app.render_silent();
    app.feed_one(SourceEvent::Tick(50));
    app.tick_timers();
    app.settle_lua();
    app.render_silent();

    let preview = app
        .window_lines_containing("session preview unavailable")
        .expect("resume overlay should report an unavailable preview");
    assert!(
        preview
            .iter()
            .any(|line| line.contains("persisted content could not be loaded")),
        "unavailable preview should explain the read failure: {preview:?}"
    );
    assert!(
        preview.iter().all(|line| !line.contains("session missing")),
        "read failure was misreported as a missing session: {preview:?}"
    );
    assert!(
        app.materialized_window_containing("session preview unavailable")
            .is_none(),
        "an unavailable placeholder must not remain attached as a virtual transcript",
    );
    assert!(app.state().active_modal.is_some());
    app.press(KeyCode::Esc);
    app.settle_lua();
    assert!(
        app.state().active_modal.is_none(),
        "resume modal should remain closable after the preview read fails"
    );
}

#[test]
fn resume_preview_mouse_drag_paints_selection_and_copies() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let guard = test_home_guard();
    {
        let mut app = TestApp::builder().build_with_test_home_guard(&guard);
        for index in 0..20 {
            app.push_transcript_block(smelt_transcript::transcript_model::Block::Text {
                content: format!("resume selectable line {index}").into(),
            });
        }
        app.save_session_and_flush();
    }
    let mut app = TestApp::builder().build_without_test_home_reset(&guard);
    app.set_terminal_size(120, 32);
    assert!(app.run_lua(r#"smelt.cmd.run("resume")"#));
    app.wait_for_lua_dialog();
    app.settle_lua();
    app.render_silent();
    app.feed_one(SourceEvent::Tick(50));
    app.tick_timers();
    app.settle_lua();

    let (col, row) = app
        .screen_position("resume selectable line 17")
        .expect("resume preview shows the saved tail");
    let (_, end_row) = app
        .screen_position("resume selectable line 18")
        .expect("resume preview shows the saved tail");
    let end = (col + 16, end_row);
    app.mouse(MouseEventKind::Down(MouseButton::Left), (col + 7, row));
    app.mouse(MouseEventKind::Drag(MouseButton::Left), end);

    // The block cursor paints over the drag endpoint cell.
    assert_eq!(
        app.highlighted_text("Visual"),
        vec!["selectable line 17", " ", "resume selectabl"],
        "drag must paint the selected resume preview text"
    );

    app.mouse(MouseEventKind::Up(MouseButton::Left), end);
    assert_eq!(
        app.tui.clipboard.kill_ring.current().text(),
        "selectable line 17\n\nresume selectable"
    );
}

#[test]
fn resume_works_again_after_the_sessions_could_not_be_listed() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        _G.lists = 0
        smelt.sessions.list = function()
            _G.lists = _G.lists + 1
            error("the connection is lost", 0)
        end
        "#,
    )
    .expect("fail to list sessions");
    for lists in 1..=2 {
        app.run_prompt_command("/resume");
        app.drive_lua_tasks();
        assert_eq!(app.lua_int_global("lists"), Some(lists));
    }
}
