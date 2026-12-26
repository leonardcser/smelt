use super::*;
use crate::app::test_harness::{SourceEvent, TestApp};

#[test]
fn prompt_colon_commands_are_only_quit_aliases() {
    assert_eq!(
        parse_from(CommandSource::Prompt(QueueStage::Turn), ":help"),
        ParsedCommand::Bare { text: ":help" }
    );
    assert_eq!(
        parse_from(CommandSource::Prompt(QueueStage::Turn), ":q"),
        ParsedCommand::Ex {
            name: "q",
            bang: false,
            arg: None
        }
    );
    assert_eq!(
        parse_from(CommandSource::Prompt(QueueStage::Turn), ":wq"),
        ParsedCommand::Ex {
            name: "wq",
            bang: false,
            arg: None
        }
    );
}

#[test]
fn cmdline_colon_commands_use_command_namespace() {
    assert_eq!(
        parse_from(CommandSource::Cmdline, ":help"),
        ParsedCommand::Ex {
            name: "help",
            bang: false,
            arg: None
        }
    );
}

#[test]
fn slash_commands_remain_prompt_commands() {
    assert_eq!(
        parse_from(CommandSource::Prompt(QueueStage::Turn), "/help"),
        ParsedCommand::Slash {
            name: "help",
            arg: None
        }
    );
}

#[test]
fn signal_feedback_yields_to_input_and_preserves_callback_order() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        _G.feedback_runs = 0
        _G.feedback_order = {}
        smelt.signal.new("test.feedback", 0)
        smelt.signal.on("test.feedback", function(value)
            _G.feedback_runs = _G.feedback_runs + 1
            table.insert(_G.feedback_order, value * 2)
            if value < 300 then smelt.signal.set("test.feedback", value + 1) end
        end)
        smelt.signal.on("test.feedback", function(value)
            table.insert(_G.feedback_order, value * 2 + 1)
        end)
        smelt.signal.set("test.feedback", 1)
    "#,
    )
    .unwrap();
    app.pump_lua();
    assert!(
        app.tui.core.signals.has_pending(),
        "feedback must yield before reaching a fixpoint"
    );
    app.type_char('x');
    assert_eq!(app.prompt_source(), "x");
    for _ in 0..8 {
        app.settle_lua();
    }
    assert_eq!(app.lua_int_global("feedback_runs"), Some(300));
    assert!(app.run_lua(
        r#"
        assert(#_G.feedback_order == 600)
        for index, value in ipairs(_G.feedback_order) do assert(value == index + 1) end
    "#
    ));
}

#[test]
fn task_resume_payloads_yield_to_input_without_losing_values() {
    for (owner_thread, cross_thread) in [(true, false), (false, true), (true, true)] {
        let mut app = TestApp::builder().build();
        app.run_lua_result(
            r#"
            _G.resume_ids = {}
            _G.resume_values = {}
            _G.parked_tasks = 0
            for index = 1, 300 do
                smelt.spawn(function()
                    _G.resume_values[index] = smelt.task.external(function(id)
                        _G.resume_ids[index] = id
                        _G.parked_tasks = _G.parked_tasks + 1
                    end)
                end)
            end
        "#,
        )
        .unwrap();
        for _ in 0..8 {
            app.settle_lua();
        }
        assert_eq!(app.lua_int_global("parked_tasks"), Some(300));
        let shared = std::sync::Arc::clone(app.tui.lua.shared());
        if cross_thread {
            let ids: Vec<u64> = app.eval_lua("return _G.resume_ids").unwrap();
            let sink = shared.resume_sink();
            std::thread::spawn(move || {
                for (index, id) in ids.into_iter().enumerate() {
                    if !owner_thread || index % 2 == 1 {
                        sink.resolve_json(id, serde_json::json!(index + 1));
                    }
                }
            })
            .join()
            .unwrap();
        }
        if owner_thread {
            app.exec_lua_entry(&format!(
                "for index, id in ipairs(_G.resume_ids) do if not {cross_thread} or index % 2 == 1 then smelt.task.resume(id, index) end end",
            ))
            .unwrap();
        }
        let main_before = shared.task_inbox.lock().unwrap().len();
        let json_before = shared.resume_inbox.lock().unwrap().len();
        app.tui.lua.pump_task_events();
        if owner_thread && cross_thread {
            assert!(shared.task_inbox.lock().unwrap().len() < main_before);
            assert!(shared.resume_inbox.lock().unwrap().len() < json_before);
        }
        let pending =
            shared.task_inbox.lock().unwrap().len() + shared.resume_inbox.lock().unwrap().len();
        assert!(
            pending >= 300 - smelt_core::lua::LUA_WORK_BATCH,
            "resume pump drained {pending} pending values"
        );
        app.type_char('x');
        assert_eq!(app.prompt_source(), "x");
        for _ in 0..16 {
            app.settle_lua();
        }
        let values: Vec<usize> = app.eval_lua("return _G.resume_values").unwrap();
        assert_eq!(values, (1..=300).collect::<Vec<_>>());
    }
}

#[test]
fn ready_lua_tasks_yield_fairly_to_input_without_losing_work() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        _G.task_runs = {0, 0, 0}
        for index = 1, 3 do
            smelt.spawn(function()
                for _ = 1, 300 do
                    _G.task_runs[index] = _G.task_runs[index] + 1
                    smelt.sleep(0)
                end
            end)
        end
    "#,
    )
    .unwrap();
    app.drive_lua_tasks_once();
    let runs: Vec<i64> = app.eval_lua("return _G.task_runs").unwrap();
    assert!(runs.iter().all(|runs| *runs > 0 && *runs < 300), "{runs:?}");
    app.type_char('x');
    assert_eq!(app.prompt_source(), "x");
    for _ in 0..8 {
        app.settle_lua();
    }
    let runs: Vec<i64> = app.eval_lua("return _G.task_runs").unwrap();
    assert_eq!(runs, vec![300; 3]);
}

#[test]
fn command_events_bracket_dispatch_once_for_prompt_and_lua() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        trace = {}
        smelt.events.on('cmd_pre', function(name) table.insert(trace, 'pre:' .. name) end)
        smelt.events.on('cmd_post', function(name) table.insert(trace, 'post:' .. name) end)
        smelt.cmd.register('probe', function(ctx)
            table.insert(trace, ctx.source)
            smelt.sleep(0)
            table.insert(trace, 'done')
        end)
    "#,
    )
    .unwrap();
    app.run_prompt_command("/probe");
    app.drive_lua_tasks();
    app.run_lua_result("smelt.cmd.run('probe')").unwrap();
    app.drive_lua_tasks();
    let trace: Vec<String> = app.eval_lua("return trace").unwrap();
    assert_eq!(
        trace,
        [
            "pre:probe",
            "terminal",
            "post:probe",
            "done",
            "pre:probe",
            "lua",
            "post:probe",
            "done"
        ]
    );
}

#[test]
fn self_queued_lua_commands_resume_without_losing_tail() {
    let mut app = TestApp::builder().build();
    let total = smelt_core::lua::MAX_PENDING_LUA_COMMANDS + 17;
    app.run_lua_result(&format!(
        r#"
        _G.command_runs = 0
        smelt.cmd.register("test.deferred", function()
            _G.command_runs = _G.command_runs + 1
            if _G.command_runs < {total} then smelt.cmd.run("test.deferred") end
        end)
        smelt.cmd.run("test.deferred")
    "#
    ))
    .unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while app.lua_int_global("command_runs") != Some(total as i64) {
        assert!(std::time::Instant::now() < deadline, "commands stalled");
        app.settle_lua();
    }
}

#[test]
fn self_queued_lua_command_yields_with_pending_work_intact() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
            _G.fuzz_command_runs = 0
            smelt.cmd.register("fuzz.self_queue", function()
                _G.fuzz_command_runs = _G.fuzz_command_runs + 1
                smelt.cmd.run("fuzz.self_queue")
            end)
            smelt.cmd.run("fuzz.self_queue")
        "#,
    )
    .expect("run self-queued command");

    let runs = app.lua_int_global("fuzz_command_runs").unwrap();
    assert!(runs > 0 && runs <= smelt_core::lua::MAX_LUA_WORK_PER_PUMP as i64);
    assert!(app.tui.lua.shared().has_pending_commands());
    app.tui.flush_lua_callbacks();
    assert!(app.lua_int_global("fuzz_command_runs").unwrap() > runs);
    assert!(app.tui.lua.shared().has_pending_commands());
}

#[test]
fn parked_lua_tasks_keep_typing_and_targeted_resume_responsive() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        parked = 0
        external_ids = {}
        for i = 1, 8192 do
            smelt.spawn(function()
                resumed = smelt.task.external(function(id)
                    external_ids[i] = id
                    parked = parked + 1
                end)
            end)
        end
    "#,
    )
    .unwrap();
    let deadline = smelt_test_support::wait::deadline();
    while app.eval_lua::<usize>("return parked").unwrap() != 8192 {
        assert!(std::time::Instant::now() < deadline);
        app.feed_one(SourceEvent::LuaWakeup);
    }
    for key in [
        crossterm::event::KeyCode::Char('x'),
        crossterm::event::KeyCode::F(3),
        crossterm::event::KeyCode::F(3),
        crossterm::event::KeyCode::F(12),
        crossterm::event::KeyCode::F(12),
    ] {
        app.press(key);
        app.render_unsettled_silent();
    }
    assert_eq!(app.state().prompt_text, "x");
    app.run_lua_result("smelt.task.resume(external_ids[#external_ids], 'targeted result')")
        .unwrap();
    app.feed_one(SourceEvent::LuaWakeup);
    assert_eq!(
        app.eval_lua::<String>("return resumed").unwrap(),
        "targeted result"
    );
    app.assert_invariants();
}
