use super::*;
use protocol::TurnEvent;

#[test]
fn restored_background_calls_keep_known_results_and_stop_unmatched_work() {
    use protocol::{BackgroundOutcome, DeliveryEvent, JobTermination, ToolOutcome};
    use smelt_transcript::content::transcript::Transcript;
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    for job in ["native:done", "native:missing"] {
        let invocation = app.tool_started(job, "bash", Default::default());
        app.tool_finished(
            invocation,
            job,
            ToolOutcome::new(
                String::new(),
                false,
                Some(serde_json::json!({"background": true, "background_id": job})),
            ),
            None,
        );
    }
    let end = DeliveryEvent::process_ended("native:done", Some(0), JobTermination::Exited)
        .ended_at(app.unix_now_ms() + 2500);
    app.push_delivery(end, "");
    let records = app
        .session
        .conversation
        .records()
        .history()
        .block_records_with_ids();
    let restored = Transcript::from_block_records_with_ids(records);
    let mut resumed = TestApp::builder().build();
    resumed
        .session
        .conversation
        .replace_transcript_from_history(restored);
    resumed.session.core.native_session = Some(resumed.session_id());
    resumed.session.sync_background_calls();
    let history = resumed.session.conversation.records().history();
    let mut calls = history
        .blocks()
        .iter()
        .filter_map(|id| history.tool_state(*id))
        .map(|s| (s.background_outcome, s.elapsed));
    assert_eq!(
        calls.next(),
        Some((
            Some(BackgroundOutcome::Completed),
            Some(std::time::Duration::from_millis(2500))
        ))
    );
    assert_eq!(calls.next(), Some((Some(BackgroundOutcome::Stopped), None)));
    // Native completion notes can arrive after the process list changes.
    resumed.push_delivery(
        DeliveryEvent::process_ended("native:missing", Some(1), JobTermination::Exited)
            .ended_at(app.unix_now_ms() + 3500),
        "",
    );
    let history = resumed.session.conversation.records().history();
    let state = history
        .tool_states()
        .find(|(_, state)| state.background_id() == Some("native:missing"))
        .unwrap()
        .1;
    assert_eq!(
        (state.background_outcome, state.elapsed),
        (
            Some(BackgroundOutcome::Failed),
            Some(std::time::Duration::from_millis(3500))
        )
    );
}

#[cfg(unix)]
pub(super) async fn request_session_completion(app: &TestApp, turn: u64) {
    use protocol::event::CONTROL_SOCKET_ENV;
    use smelt_control::door::complete;
    let control = &app.session.core.session_control;
    control.initialize().unwrap();
    complete(
        control.shell_env()[CONTROL_SOCKET_ENV].as_ref(),
        app.session.conversation.id().to_owned(),
        Some(turn),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_status_waits_for_notifying_background_jobs() {
    use smelt_control::public_status::PublicState;
    let mut app = TestApp::builder().build();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.session.core.jobs.set_completion_sender(tx);
    let jobs = app.session.core.jobs.clone();
    let cwd = app.tui.core.env.cwd();
    let id = jobs
        .spawn_background(
            "sleep 0.02",
            &Default::default(),
            &cwd,
            std::time::Instant::now(),
        )
        .await
        .unwrap();
    assert_eq!(app.public_status_state_reason().0, PublicState::Waiting);
    app.start_turn(1);
    assert_eq!(app.public_status_state_reason().0, PublicState::Busy);
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    assert_eq!(app.public_status_state_reason().0, PublicState::Waiting);
    let completion = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completion.id, id);
    assert_eq!(
        app.public_status_state_reason().0,
        PublicState::Waiting,
        "delivery is still pending"
    );
    app.session.handle_job_completed(completion);
    assert_eq!(app.public_status_state_reason().0, PublicState::Busy);
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    assert_ne!(app.public_status_state_reason().0, PublicState::Waiting);
    assert_ne!(app.public_status_state_reason().0, PublicState::Completed);
    let detached = jobs
        .spawn_background_with_notification(
            "sleep 30",
            None,
            &Default::default(),
            &cwd,
            std::time::Instant::now(),
            false,
        )
        .await
        .unwrap();
    assert_ne!(app.public_status_state_reason().0, PublicState::Waiting);
    jobs.stop(&detached).await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_turn_stops_counting_the_command_it_waits_for() {
    use smelt_tools::process::JobRunConfig;
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    // The engine ends the command later than the app cancels the turn.
    let ended = tokio_util::sync::CancellationToken::new();
    let config = JobRunConfig {
        description: None,
        timeout: None,
        shell: Default::default(),
        cwd: app.tui.core.env.cwd(),
        started_at: std::time::Instant::now(),
        cancel: Some(ended.clone()),
        background_on_timeout: true,
        waiting_call: Some("call".into()),
    };
    let jobs = app.session.core.jobs.clone();
    let (output, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let command = tokio::spawn(async move {
        let on_line = |line| drop(output.send(line));
        jobs.run("echo ready; exec sleep 30", config, on_line).await
    });
    assert_eq!(lines.recv().await.as_deref(), Some("ready"));
    assert_eq!(app.session.core.running_process_count(), 1);

    app.cancel();

    assert_eq!(
        app.session.core.jobs.running_count(),
        1,
        "it has not ended yet"
    );
    assert_eq!(app.session.core.running_process_count(), 0);
    assert!(app.session.check_no_work().is_ok());
    ended.cancel();
    command.await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_status_completed_survives_focus_until_next_turn() {
    use smelt_control::public_status::PublicState;
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    request_session_completion(&app, 1).await;
    assert_eq!(app.public_status_state_reason().0, PublicState::Busy);
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    assert_eq!(app.public_status_state_reason().0, PublicState::Completed);
    app.set_terminal_focus(false);
    assert_eq!(app.public_status_state_reason().0, PublicState::Completed);
    app.set_terminal_focus(true);
    assert_eq!(app.public_status_state_reason().0, PublicState::Completed);
    app.start_turn(2);
    assert_eq!(app.public_status_state_reason().0, PublicState::Busy);
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    assert_ne!(app.public_status_state_reason().0, PublicState::Completed);
    app.start_turn(3);
    request_session_completion(&app, 3).await;
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Cancelled { by: None });
    assert_ne!(app.public_status_state_reason().0, PublicState::Completed);
    app.start_turn(4);
    request_session_completion(&app, 4).await;
    assert!(app
        .run_session_lua(r#"smelt.settings.auto_continue = 'always'"#)
        .is_ok());
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    assert_eq!(app.public_status_state_reason().0, PublicState::Busy);
    assert!(!app.session.conversation.document().turns().is_completed());
    assert!(app
        .toast()
        .is_some_and(|notice| notice.summary.contains("session completion not applied")));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_session_stays_completed_in_its_next_process() {
    use smelt_control::public_status::PublicState;
    let guard = test_home_guard();
    let mut app = TestApp::builder().build_with_test_home_guard(&guard);
    let session = app.session_id();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text(
        "wrap up",
    )));
    app.start_turn(1);
    request_session_completion(&app, 1).await;
    app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
    app.session.save_session_and_flush();
    drop(app);

    let mut resumed = TestApp::builder().build_without_test_home_reset(&guard);
    assert!(resumed.resume_session(&session));
    assert_eq!(
        resumed.public_status_state_reason().0,
        PublicState::Completed
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_status_completion_is_invalidated_by_history_changes() {
    use smelt_control::public_status::PublicState;
    for reset in [false, true] {
        let mut app = TestApp::builder().build();
        app.start_submitted_turn("task");
        let turn_id = app.current_turn_id().unwrap();
        request_session_completion(&app, turn_id).await;
        app.discard_turn(smelt_harness::session::turn::TurnEnd::Complete);
        assert_eq!(app.public_status_state_reason().0, PublicState::Completed);
        if reset {
            app.reset_session();
        } else {
            app.rewind_to_start();
        }
        assert_ne!(app.public_status_state_reason().0, PublicState::Completed);
    }
}

#[test]
fn smelt_work_busy_pushes_token_and_flips_work_cells() {
    let mut app = TestApp::builder().build();
    let lua_ok = app
        .run_session_lua(
            r#"
                _G._busy_handle = smelt.work.busy("syncing")
            "#,
        )
        .is_ok();
    assert!(lua_ok, "smelt.work.busy snippet failed");
    app.tick_signals();
    let state: String = app
        .session
        .eval_lua(r#"return smelt.signal.get("work_state")"#)
        .expect("work_state");
    assert_eq!(state, "busy");
    let label: String = app
        .session
        .eval_lua(r#"return smelt.signal.get("work_label")"#)
        .expect("work_label");
    assert_eq!(label, "syncing");
    let (count, first_label): (i64, String) = app
        .session
        .eval_lua(
            r#"
                local s = smelt.signal.get("work_busy")
                return #s, s[1].label
                "#,
        )
        .expect("work_busy");
    assert_eq!(count, 1);
    assert_eq!(first_label, "syncing");

    let ok = app
        .run_session_lua("_G._busy_handle:remove(); _G._busy_handle = nil")
        .is_ok();
    assert!(ok);
    app.tick_signals();
    let state_after: String = app
        .session
        .eval_lua(r#"return smelt.signal.get("work_state")"#)
        .expect("work_state post-release");
    assert_eq!(state_after, "idle");
}

#[test]
fn a_command_that_waits_for_the_session_says_that_it_loads() {
    let mut app = TestApp::builder().build();
    app.sync();
    let source = crate::commands::CommandSource::Prompt(smelt_kernel::queue::QueueStage::Turn);
    app.tui.run_command_line("/skills", source);
    let shown = |app: &mut TestApp| {
        app.tui.tick_timers();
        app.tui.publish_diff_signals();
        let read =
            r#"return smelt.signal.get("work_state") .. " " .. smelt.signal.get("work_label")"#;
        app.eval_lua::<String>(read).expect("work signals")
    };
    assert_eq!(shown(&mut app), "idle ", "a fast answer needs no notice");
    app.clock.advance(std::time::Duration::from_millis(200));
    assert_eq!(shown(&mut app), "busy loading");

    app.drive_lua_tasks();
    app.wait_for_lua_dialog();
    assert_eq!(shown(&mut app), "idle ");
}

#[test]
fn fast_mode_shows_before_the_session_answers() {
    let mut app = TestApp::builder().build();
    app.sync();
    app.tui
        .change_session(smelt_control::SessionChange::SetFastMode { enabled: true });
    let shown: bool = app
        .eval_lua(r#"return smelt.signal.get("fast_mode")"#)
        .expect("fast mode");
    assert!(shown);
}

#[test]
fn custom_mode_get_returns_a_copy_with_default_style() {
    let mut app = TestApp::builder().build();
    let group: String = app
        .eval_lua(
            r#"
            smelt.mode.register({ name = "review" })
            local copy = smelt.mode.get("review")
            copy.hl_group = "Changed"
            return smelt.mode.get("review").hl_group
            "#,
        )
        .expect("custom mode highlight group");

    assert_eq!(group, "SmeltModeDefault");
}

#[test]
fn statusline_can_truncate_items_in_the_middle() {
    let mut app = TestApp::builder().build();
    let row: String = app
        .eval_lua(
            r#"
            local bar = require("smelt._bar")
            local row = bar.layout_strip({
              {
                text = "smelt/.worktrees/test",
                style = { fg = "Comment" },
                priority = 7,
                truncatable = true,
                truncate = "middle",
              },
            }, 14, { bg = "SmeltStatusBg", separator_style = { fg = "SmeltSeparator", dim = true } })
            return row.text
            "#,
        )
        .expect("compose statusline");

    assert_eq!(row, "smelt/…/test  ");
}

#[test]
fn statusline_spacing_respects_text_and_block_items() {
    let mut app = TestApp::builder().build();
    let row: String = app
        .eval_lua(
            r#"
            local bar = require("smelt._bar")
            local row = bar.layout_strip({
              { text = "repo", style = { fg = "Comment" } },
              { text = "tok/s", style = { fg = "Comment" } },
              { text = " INSERT ", style = { hl_group = "SmeltVimInsert" } },
              { text = " ⚡yolo ", style = { hl_group = "SmeltModeDefault" } },
              { text = "procs", style = { fg = "SmeltProcess" }, separated = true },
            }, 80, { bg = "SmeltStatusBg", separator_style = { fg = "SmeltSeparator", dim = true } })
            return row.text
            "#,
        )
        .expect("compose statusline");

    assert!(
        row.starts_with("repo tok/s  INSERT  ⚡yolo  procs"),
        "{row:?}"
    );
}

#[test]
fn statusline_separates_first_inline_indicator_after_pills() {
    let mut app = TestApp::builder().build();
    let row: String = app
        .eval_lua(
            r#"
            local bar = require("smelt._bar")
            local row = bar.layout_strip({
              { text = " INSERT ", style = { hl_group = "SmeltVimInsert" } },
              { text = " ⚡yolo ", style = { hl_group = "SmeltModeDefault" } },
              { text = "14 procs", style = { fg = "SmeltProcess" }, separated = true },
              { text = "permission pending", style = { fg = "SmeltAccent" }, separated = true },
            }, 80, { bg = "SmeltStatusBg", separator_style = { fg = "SmeltSeparator", dim = true } })
            return row.text
            "#,
        )
        .expect("compose statusline");

    assert!(
        row.starts_with(" INSERT  ⚡yolo  14 procs · permission pending"),
        "{row:?}"
    );
}

#[test]
fn spinner_redraw_restores_the_terminal_cursor_before_displaying_the_frame() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(48, 12);
    app.start_turn(1);
    assert!(app.run_lua(
        r#"
        _G.animation_now = 0
        smelt.time.now_ms = function() return _G.animation_now end
        "#,
    ));

    app.render_normal_to(&mut std::io::sink());
    assert!(app.run_lua("_G.animation_now = 800"));

    let mut output = Vec::new();
    app.render_normal_to(&mut output);

    const END_SYNCHRONIZED_UPDATE: &[u8] = b"\x1b[?2026l";
    let frame = output
        .strip_suffix(END_SYNCHRONIZED_UPDATE)
        .expect("frame should end its synchronized update");
    assert_eq!(
        frame.last(),
        Some(&b'H'),
        "frame must restore the hidden terminal cursor after painting the spinner: {output:?}"
    );
}

#[test]
fn persistent_selection_sweeps_once_without_moving_text() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.set_terminal_size(90, 12);
    assert!(app.run_lua("smelt.reasoning.set('persistent')"));
    app.fire_launch_ready();
    let resting = app.render_to_frame();
    let x = app.screen_position("persistent").unwrap().0 as usize;
    let colors = |app: &TestApp, frame: &smelt_edit::SnapshotFrame| {
        (0..10)
            .map(|i| app.bar_cell_style(frame, x + i).unwrap())
            .collect::<Vec<_>>()
    };
    let base = colors(&app, &resting);
    assert!(base.iter().all(|style| style == &base[0]));
    assert!(app.run_lua("assert(smelt.prompt.top:builtin('reasoning').render({}).paint == nil)"));

    assert!(app.run_lua("smelt.reasoning.set('high')"));
    app.type_text("/reasoning persistent");
    app.press(KeyCode::Enter);
    app.render_to_frame();
    let first = app.advance_animation(150);
    let early = colors(&app, &first);
    assert_ne!(early[0], base[0], "highlight reaches the first letter");
    assert_eq!(early[9], base[9]);
    let later = app.advance_animation(500);
    let late = colors(&app, &later);
    assert_eq!(late[0], base[0]);
    assert_ne!(late[7], base[7], "highlight travels right");
    assert_eq!(first.rows, later.rows, "only color changes");

    let finished = app.advance_animation(300);
    assert_eq!(colors(&app, &finished), base);
    assert!(app.run_lua("assert(smelt.prompt.top:builtin('reasoning').render({}).paint == nil)"));
    assert!(app.run_lua("smelt.reasoning.set('persistent')"));
    let same_selection = app.advance_animation(150);
    assert_eq!(
        colors(&app, &same_selection),
        base,
        "same selection does not replay"
    );
    assert!(app.run_lua("smelt.reasoning.set('high')"));
    assert!(app.run_lua("smelt.reasoning.set('persistent')"));
    let replay = app.advance_animation(150);
    assert_ne!(colors(&app, &replay)[0], base[0]);
    app.reload_lua();
    assert!(app.run_lua("assert(smelt.prompt.top:builtin('reasoning').render({}).paint == nil)"));
    assert!(!app.lua_messages_contain("error"));
}

#[test]
fn reasoning_selection_stops_on_typing_or_work_without_restarting() {
    for typing in [true, false] {
        let mut app = TestApp::builder().with_vim(false).build();
        app.fire_launch_ready();
        assert!(app.run_lua("smelt.reasoning.set('persistent')"));
        app.advance_animation(150);
        assert!(
            app.run_lua("assert(smelt.prompt.top:builtin('reasoning').render({}).paint ~= nil)")
        );
        if typing {
            app.type_text("hello");
        } else {
            app.start_turn(1);
        }
        assert!(
            app.run_lua("assert(smelt.prompt.top:builtin('reasoning').render({}).paint == nil)")
        );
        if !typing {
            assert!(app.run_lua("smelt.reasoning.set('high')"));
            assert!(app.run_lua("smelt.reasoning.set('persistent')"));
            assert!(app.finish_turn());
        }
        app.advance_animation(150);
        assert!(
            app.run_lua("assert(smelt.prompt.top:builtin('reasoning').render({}).paint == nil)")
        );
    }
}

#[test]
fn reasoning_bar_source_customizes_motion_and_styles_from_lua() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.fire_launch_ready();
    assert!(app.run_lua(
        r##"
        custom_reasoning = smelt.reasoning.source({
          animate = { "high" }, duration_ms = 300, width = 5,
          highlight = "#ffffff", styles = { high = { fg = "#123456", bold = true } },
        })
        smelt.prompt.top:add("reasoning", custom_reasoning)
        smelt.reasoning.set("high")
    "##
    ));
    app.advance_animation(100);
    assert!(app.run_lua(
        r#"
        local item = custom_reasoning.render({})
        assert(item.text == "high" and item.style.bold and item.paint)
        assert(smelt.reasoning.source({ animate = false }).render({}).paint == nil)
        assert(not pcall(smelt.reasoning.source, { duration_ms = 0 }))
        assert(not pcall(smelt.reasoning.source, { width = -1 }))
    "#
    ));
    app.advance_animation(250);
    assert!(app.run_lua("assert(custom_reasoning.render({}).paint == nil)"));
    assert!(!app.lua_messages_contain("error"));
}

#[test]
fn moved_reasoning_source_clears_pending_marker_when_usage_applies_effort() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(
        r#"
        local top = smelt.prompt.top
        smelt.statusline:clear()
        smelt.statusline:add("reasoning", top:builtin("reasoning"))
        top:remove("reasoning")
        "#,
    ));
    app.start_turn(1);
    app.render_to_frame();
    assert!(app.run_lua("smelt.reasoning.set('high')"));
    let pending = app.render_to_frame();
    assert_eq!(pending.rows.last().unwrap().trim(), "high*");

    app.record_visible_token_usage(protocol::TokenUsage {
        context_tokens: Some(100),
        ..Default::default()
    });
    assert!(!app.session.reasoning_effort_pending());
    let applied = app.render_to_frame();
    assert_eq!(applied.rows.last().unwrap().trim(), "high");
}

#[test]
fn working_indicator_follows_the_turn_lifecycle() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(64, 10);
    app.start_turn(1);

    let bar_row = |frame: String| {
        frame
            .lines()
            .find(|line| line.starts_with('─'))
            .expect("prompt bar row")
            .to_owned()
    };
    let at = |app: &mut TestApp, now_ms: u32| {
        assert!(app.run_lua(&format!(
            "smelt.time.now_ms = function() return {now_ms} end
             smelt.prompt.top:invalidate()"
        )));
        bar_row(app.render_to_frame().text())
    };

    // The turn starts with the coal catching while the word types in.
    let first = at(&mut app, 0);
    assert!(first.starts_with("─ ●"), "{first}");
    assert!(first.contains("…"), "{first}");
    assert!(!first.contains("working"), "{first}");

    let typing = at(&mut app, 180);
    assert!(typing.contains("work…"), "{typing}");
    assert!(!typing.contains("working"), "{typing}");

    let typed = at(&mut app, 600);
    assert!(typed.starts_with("─ ●"), "{typed}");
    assert!(typed.contains("working…"), "{typed}");

    // The word is steady: streaming and tool activity do not change it.
    app.engine_event(protocol::EngineEvent::Turn(TurnEvent::TextDelta {
        delta: "hi".into(),
    }));
    app.tool_started("call-1", "bash", Default::default());
    let busy = at(&mut app, 2500);
    assert!(busy.starts_with("─ ●"), "{busy}");
    assert!(busy.contains("working…"), "{busy}");

    // A failed request waits out a backoff: the coal stays banked under the retry label.
    assert!(app.run_lua("smelt.signal._get = smelt.signal.get"));
    let force = |app: &mut TestApp, state: &str, label: &str, remaining_ms: u32| {
        assert!(app.run_lua(&format!(
            r#"
            local values = {{
              work_state = "{state}",
              work_label = "{label}",
              work_retry_remaining_ms = {remaining_ms},
            }}
            smelt.signal.get = function(name)
              if values[name] ~= nil then return values[name] end
              return smelt.signal._get(name)
            end
            "#
        )));
    };
    force(&mut app, "retrying", "retrying", 4000);
    at(&mut app, 2600);
    let waiting = at(&mut app, 3000);
    assert!(waiting.starts_with("─ ●"), "{waiting}");
    assert!(waiting.contains("retrying…"), "{waiting}");
    force(&mut app, "retrying", "retrying", 1000);
    let nearly = at(&mut app, 3800);
    assert!(nearly.starts_with("─ ●"), "{nearly}");
    assert!(nearly.contains("retrying…"), "{nearly}");

    // A dialog pauses the turn: a still coal and the dim paused label.
    force(&mut app, "paused", "paused", 0);
    let paused = at(&mut app, 4500);
    assert!(paused.starts_with("─ ● paused "), "{paused}");
    assert!(!paused.contains("…"), "{paused}");
    assert_eq!(paused, at(&mut app, 5100));

    // Done cools the coal to gray, and it stays.
    assert!(app.run_lua("smelt.signal.get = smelt.signal._get"));
    assert!(app.finish_turn());
    let cooling = at(&mut app, 6000);
    assert!(cooling.starts_with("─ ●"), "{cooling}");
    assert!(cooling.contains("done"), "{cooling}");
    // The fade lands on the very color the finished dot keeps: no faint attribute
    // that would make it jump darker once the fade ends.
    let dot_style = |app: &mut TestApp, now_ms: u32| {
        assert!(app.run_lua(&format!(
            "smelt.time.now_ms = function() return {now_ms} end
             smelt.prompt.top:invalidate()"
        )));
        let frame = app.render_to_frame();
        let text = frame.text();
        let row = text.lines().position(|line| line.starts_with('─')).unwrap();
        frame
            .styles_text()
            .lines()
            .skip(1)
            .find_map(|line| {
                let mut parts = line.split_whitespace();
                let (y, x, len): (usize, usize, usize) = (
                    parts.next()?.parse().ok()?,
                    parts.next()?.parse().ok()?,
                    parts.next()?.parse().ok()?,
                );
                (y == row && x <= 2 && 2 < x + len).then(|| parts.collect::<Vec<_>>().join(" "))
            })
            .expect("styled dot")
    };
    let landing = dot_style(&mut app, 6990);
    let settled = dot_style(&mut app, 9000);
    assert!(!settled.contains("dim"), "{settled}");
    let channels = |style: &str| -> Vec<i32> {
        style
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok())
            .collect()
    };
    for (end, rest) in channels(&landing).iter().zip(channels(&settled)) {
        assert!(
            (end - rest).abs() <= 2,
            "fade ends at {landing}, dot settles at {settled}"
        );
    }
    let done = at(&mut app, 8000);
    assert!(done.starts_with("─ ● done"), "{done}");
    assert!(!done.contains("working"), "{done}");
}

/// The green channel of a style string such as `fg=Rgb { r: 1, g: 2, b: 3 } attrs=bold`.
fn green(style: &str) -> i32 {
    style
        .split("g: ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| panic!("no green channel in {style}"))
}

#[test]
fn working_coal_heats_while_a_tool_call_is_pending_and_cools_after() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(64, 10);
    app.start_turn(1);

    let set_now = |app: &mut TestApp, now_ms: u32| {
        assert!(app.run_lua(&format!(
            "smelt.time.now_ms = function() return {now_ms} end"
        )));
    };
    // Sampling at multiples of the 1600 ms breath keeps the breathing phase fixed.
    let coal_at = |app: &mut TestApp, now_ms: u32| {
        set_now(app, now_ms);
        assert!(app.run_lua("smelt.prompt.top:invalidate()"));
        let frame = app.render_to_frame();
        green(&app.working_dot_style(&frame).expect("styled coal"))
    };

    coal_at(&mut app, 0);
    let idle = coal_at(&mut app, 1600);
    let still_idle = coal_at(&mut app, 4800);
    assert_eq!(
        idle, still_idle,
        "an idle turn leaves the coal at its minimum"
    );

    set_now(&mut app, 4900);
    let invocation = app.tool_started("call-1", "bash", Default::default());
    coal_at(&mut app, 4900);
    let early = coal_at(&mut app, 8000);
    assert!(
        early > idle,
        "a tool call warms the coal: {early} vs {idle}"
    );
    let long = coal_at(&mut app, 12800);
    assert!(
        long > early,
        "a pending call keeps warming it: {long} vs {early}"
    );

    set_now(&mut app, 12900);
    app.tool_finished(
        invocation,
        "call-1",
        protocol::ToolOutcome::new(String::new(), false, None),
        Some(8000),
    );
    coal_at(&mut app, 12900);
    let cooling = coal_at(&mut app, 17600);
    let cooled = coal_at(&mut app, 60800);
    assert!(
        cooling < long,
        "heat falls once the call ends: {cooling} vs {long}"
    );
    assert!(
        cooled <= idle + 1,
        "and settles back to the minimum: {cooled} vs {idle}"
    );
}

#[test]
fn working_word_rests_in_gray_and_a_sweep_flares_it() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(64, 10);
    app.start_turn(1);

    let first_letter = |app: &mut TestApp, now_ms: u32| {
        assert!(app.run_lua(&format!(
            "smelt.time.now_ms = function() return {now_ms} end
             smelt.prompt.top:invalidate()"
        )));
        let frame = app.render_to_frame();
        green(&app.bar_cell_style(&frame, 4).expect("styled letter"))
    };

    first_letter(&mut app, 0);
    let landing = first_letter(&mut app, 50);
    let resting = first_letter(&mut app, 1900);
    let swept = first_letter(&mut app, 2250);
    let next_sweep = first_letter(&mut app, 4450);
    assert!(landing > 240, "a letter lands white-hot: {landing}");
    assert!(
        (150..=156).contains(&resting),
        "and rests at the built-in gray: {resting}"
    );
    assert!(
        swept > resting + 50,
        "the sweep flares it: {swept} vs {resting}"
    );
    assert!(
        next_sweep > resting + 50,
        "and it sweeps again: {next_sweep} vs {resting}"
    );
}

#[test]
fn working_word_sweep_is_locked_to_the_wall_clock() {
    let first_letter_at = |appeared_ms: u32, now_ms: u32| {
        let mut app = TestApp::builder().build();
        app.set_terminal_size(64, 10);
        app.start_turn(1);
        let mut paint = |now_ms: u32| {
            assert!(app.run_lua(&format!(
                "smelt.time.now_ms = function() return {now_ms} end
                 smelt.prompt.top:invalidate()"
            )));
            app.render_to_frame()
        };
        paint(appeared_ms);
        let frame = paint(now_ms);
        green(&app.bar_cell_style(&frame, 4).expect("styled letter"))
    };

    for now_ms in [2250, 3000, 4450] {
        assert_eq!(
            first_letter_at(0, now_ms),
            first_letter_at(600, now_ms),
            "instances that started at different moments agree at {now_ms}"
        );
    }
}

#[test]
fn tick_event_advances_virtual_clock() {
    let mut app = TestApp::builder().build();
    let before = app.core_probe().clock.instant_now();
    app.feed_one(SourceEvent::Tick(500));
    let after = app.core_probe().clock.instant_now();
    assert_eq!(after - before, Duration::from_millis(500));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_background_process_output_expands_in_transcript() {
    let guard = test_home_guard();
    let mut app = TestApp::builder()
        .with_vim(true)
        .build_with_test_home_guard(&guard);
    app.set_terminal_size(90, 24);
    let (completion_tx, mut completion_rx) = tokio::sync::mpsc::unbounded_channel();
    app.session.core.jobs.set_completion_sender(completion_tx);
    app.session
        .core
        .jobs
        .spawn_background_with_notification(
            "printf '\\033[32mbackground stdout\\033[0m\\n'; printf 'background stderr\\n' >&2; exit 7",
            Some("Print both streams".into()),
            &smelt_tools::process::ShellSpec::default(),
            &app.tui.core.env.cwd(),
            std::time::Instant::now(),
            true,
        )
        .await
        .expect("spawn background process");
    let completion = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, completion_rx.recv())
        .await
        .expect("background process should complete")
        .expect("completion notification");
    app.session.core.jobs.clear();
    app.session.handle_job_completed(completion);
    app.wait_for_session_lifecycle();

    let collapsed = app.render_to_frame().text();
    assert!(
        collapsed.contains("background process Print both streams exited with code 7"),
        "{collapsed}"
    );
    assert!(!collapsed.contains("background stdout"), "{collapsed}");
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.press(KeyCode::Enter);

    let expanded = app.render_to_frame().text();
    assert!(expanded.contains("background stdout"), "{expanded}");
    assert!(expanded.contains("background stderr"), "{expanded}");
    app.press(KeyCode::Enter);
    assert!(!app.render_to_frame().text().contains("background stdout"));

    app.wait_for_turn_dispatch();
    assert!(app.finish_turn());
    app.wait_for_turn_dispatch();
    app.save_session_and_flush();
    let session_id = app.session_snapshot().id;
    drop(app);

    let mut resumed = TestApp::builder()
        .with_vim(true)
        .build_without_test_home_reset(&guard);
    resumed.set_terminal_size(90, 24);
    assert!(resumed.resume_session(&session_id));
    assert!(!resumed
        .render_to_frame()
        .text()
        .contains("background stdout"));
    resumed.focus_transcript();
    resumed.configure_transcript_vim(true, VimMode::Normal);
    resumed.type_text("gg");
    resumed.press(KeyCode::Enter);
    let expanded = resumed.render_to_frame().text();
    assert!(expanded.contains("background stdout"), "{expanded}");
    assert!(expanded.contains("background stderr"), "{expanded}");
}

#[test]
fn grouped_background_process_output_expands_with_keyboard() {
    let mut app = TestApp::builder().with_vim(true).build();
    app.set_terminal_size(90, 24);
    for (id, code, output) in [("proc_1", 0, "tests passed"), ("proc_2", 7, "build failed")] {
        let event = protocol::DeliveryEvent::process_ended(
            id,
            Some(code),
            protocol::JobTermination::Exited,
        );
        app.push_delivery(event, output);
    }
    let collapsed = app.render_to_frame().text();
    assert!(
        collapsed.contains("background processes finished: 2"),
        "{collapsed}"
    );
    assert!(!collapsed.contains("tests passed"), "{collapsed}");
    app.focus_transcript();
    app.configure_transcript_vim(true, VimMode::Normal);
    app.type_text("gg");
    app.press(KeyCode::Enter);
    let expanded = app.render_to_frame().text();
    assert!(expanded.contains("tests passed"), "{expanded}");
    assert!(expanded.contains("build failed"), "{expanded}");
    app.press(KeyCode::Enter);
    assert!(!app.render_to_frame().text().contains("tests passed"));
}

#[test]
fn background_process_output_mouse_focus_and_enter_expand_beyond_preview_limit() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = TestApp::builder().build();
    app.set_terminal_size(90, 24);
    assert!(app.run_lua("smelt.settings.transcript = { limits = { tool_output_rows = 3 } }"));
    let event =
        protocol::DeliveryEvent::process_ended("proc_1", Some(0), protocol::JobTermination::Exited);
    let output = (0..30)
        .map(|n| format!("line {n:02}: café\n"))
        .collect::<String>();
    app.push_delivery(event, &output);
    let collapsed = app.render_to_frame().text();
    let row = collapsed
        .lines()
        .position(|line| line.trim() == "30 lines")
        .expect("collapsed output affordance") as u16;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.feed_one(SourceEvent::Term(Event::Mouse(MouseEvent {
            kind,
            row,
            column: 3,
            modifiers: KeyModifiers::empty(),
        })));
    }
    app.press(KeyCode::Enter);
    app.render_silent();
    assert!(
        transcript_total_rows(&app) >= 31,
        "expanded output must not be capped"
    );

    assert!(app.run_lua("smelt.transcript.fold({ kind = 'delivery' }, 'peek')"));
    let peek = app.render_to_frame().text();
    assert!(peek.contains("line 29: café"), "{peek}");
    assert!(!peek.contains("line 00: café"), "{peek}");
    assert!(transcript_total_rows(&app) < 10);
    app.set_terminal_size(28, 24);
    app.render_silent();
    app.assert_invariants();
}

#[test]
fn job_completion_after_final_request_starts_follow_up_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(7);

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "4242".into(),
            name: None,
            exit_code: Some(1),
            termination: protocol::JobTermination::Exited,
            output: "queued output".into(),
        });
    assert_eq!(app.conversation_probe().pending.appends().len(), 1);

    assert!(app.finish_turn());
    app.wait_for_turn_dispatch();
    app.feed_one(SourceEvent::Tick(0));

    assert!(app.agent_running());
    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(command)
            if matches!(
                command.as_ref(),
                protocol::UiCommand::StartTurn(payload)
                    if payload.input.note_ref().is_some_and(|note|
                        note.text() == "background process 4242 exited with code 1"
                            && note.delivery_body() == Some("queued output"))
            )
    )));
}

#[test]
fn platform_completion_before_ready_turn_complete_starts_follow_up_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(7);
    app.inject_engine(protocol::EngineEvent::Turn(TurnEvent::TurnComplete {
        turn_id: 7,
        history: None,
        meta: None,
    }))
    .expect("queue ready turn completion");

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "4242".into(),
            name: None,
            exit_code: Some(1),
            termination: protocol::JobTermination::Exited,
            output: "queued output".into(),
        });
    assert_eq!(app.conversation_probe().pending.appends().len(), 1);

    app.session.drain_engine_outputs();
    app.wait_for_turn_dispatch();

    assert!(app.agent_running());
    assert!(app.drain_engine_sends().iter().any(|command| matches!(
        command,
        protocol::UiCommand::StartTurn(payload)
            if payload.input.note_ref().is_some_and(|note|
                note.text() == "background process 4242 exited with code 1"
                    && note.delivery_body() == Some("queued output"))
    )));
}

#[test]
fn job_completion_consumed_mid_turn_does_not_start_follow_up_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(7);
    let note = protocol::HistoryNote::delivery(
        protocol::DeliveryEvent::process_ended("4242", Some(0), protocol::JobTermination::Exited),
        "",
    );

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "4242".into(),
            name: None,
            exit_code: Some(0),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });
    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryAppended {
            turn_id: 7,
            delta: protocol::HistoryDelta::new(
                app.session_snapshot().history.len(),
                vec![protocol::HistoryItem::note(note)],
            ),
        },
    )));
    assert_eq!(app.conversation_probe().pending.appends().len(), 0);

    assert!(app.finish_turn());

    assert!(!app.agent_running());
}

#[test]
fn mid_turn_job_completions_wait_dimmed_at_the_transcript_end() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(90, 24);
    app.start_turn(7);
    let mut notes = Vec::new();
    for (id, code) in [("4242", 0), ("4243", 1)] {
        app.session
            .handle_job_completed(smelt_tools::process::JobCompletion {
                id: id.into(),
                name: None,
                exit_code: Some(code),
                termination: protocol::JobTermination::Exited,
                output: String::new(),
            });
        notes.push(protocol::HistoryItem::note(
            protocol::HistoryNote::delivery(
                protocol::DeliveryEvent::process_ended(
                    id,
                    Some(code),
                    protocol::JobTermination::Exited,
                ),
                "",
            ),
        ));
        let frame = app.render_to_frame();
        let expected = if code == 0 {
            "background process 4242 finished successfully"
        } else {
            "background processes finished: 2, 1 failed: 4243 exited with code 1"
        };
        let (col, row) = app
            .screen_position(expected)
            .unwrap_or_else(|| panic!("{}", frame.text()));
        assert!(frame.styles[row as usize][col as usize].dim);
        assert_eq!(
            frame.text().matches("background process").count(),
            1,
            "pending notes group: {}",
            frame.text()
        );
    }
    let lines = transcript_viewport_lines(&app);
    assert!(
        lines
            .iter()
            .rfind(|line| !line.trim().is_empty())
            .is_some_and(|line| line.contains("background processes finished: 2")),
        "pending notes end the transcript: {lines:?}"
    );

    app.feed_one(SourceEvent::engine(protocol::EngineEvent::Turn(
        TurnEvent::HistoryAppended {
            turn_id: 7,
            delta: protocol::HistoryDelta::new(app.session_snapshot().history.len(), notes),
        },
    )));
    let frame = app.render_to_frame();
    let (col, row) = app
        .screen_position("background processes finished: 2, 1 failed: 4243 exited with code 1")
        .unwrap_or_else(|| panic!("{}", frame.text()));
    assert!(!frame.styles[row as usize][col as usize].dim);
    assert!(transcript_viewport_lines(&app)
        .iter()
        .any(|line| line.contains("background processes finished: 2")));
}

#[test]
fn pending_job_completions_scroll_with_the_transcript() {
    let mut app = TestApp::builder().build();
    app.set_terminal_size(60, 14);
    app.start_turn(7);
    for index in 0..12 {
        app.push_user_block(&format!("message {index}"));
    }
    app.render_to_frame();
    app.pin_transcript_scroll(0);
    app.render_to_frame();
    let scrolled = transcript_viewport_lines(&app);
    assert!(
        scrolled.iter().any(|line| line.contains("message 0")),
        "{scrolled:?}"
    );
    let top = app.tui.transcript_scroll_top();

    app.session
        .handle_job_completed(smelt_tools::process::JobCompletion {
            id: "4242".into(),
            name: None,
            exit_code: Some(0),
            termination: protocol::JobTermination::Exited,
            output: String::new(),
        });
    let frame = app.render_to_frame();
    assert!(
        !frame.text().contains("background process"),
        "{}",
        frame.text()
    );
    assert_eq!(transcript_viewport_lines(&app), scrolled);
    assert_eq!(app.tui.transcript_scroll_top(), top);

    app.jump_transcript_to_bottom();
    let frame = app.render_to_frame();
    let (col, row) = app
        .screen_position("background process 4242 finished successfully")
        .unwrap_or_else(|| panic!("{}", frame.text()));
    assert!(frame.styles[row as usize][col as usize].dim);
}

#[test]
fn ps_opens_while_the_agent_is_working() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.type_text("/ps");
    app.press(KeyCode::Enter);
    app.feed_one(SourceEvent::LuaWakeup);
    assert!(
        app.state().active_modal.is_some(),
        "/ps must open during a turn"
    );
    assert!(app
        .render_to_frame()
        .text()
        .contains("no background processes"));
}
