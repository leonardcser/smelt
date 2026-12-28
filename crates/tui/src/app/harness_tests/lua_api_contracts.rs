use super::*;

#[test]
fn plugin_data_contracts() {
    let mut app = TestApp::builder().build();
    assert!(app.run_lua(r#"
        smelt.spawn(function()
            local ok, err = pcall(function()
                assert(smelt.path.state_dir() and smelt.path.data_dir() and smelt.path.cache_dir())
                local db = smelt.sqlite.open(':memory:')
                db:execute('CREATE TABLE events (id INTEGER PRIMARY KEY, name TEXT)')
                db:transaction({{'INSERT INTO events VALUES (?, ?)', {1, "it's ok"}}})
                assert(not pcall(db.transaction, db, {{'DELETE FROM events'}, {'COMMIT'}}))
                local success, failure = pcall(db.transaction, db, {{'DELETE FROM events'}, {'bad SQL'}})
                assert(not success and tostring(failure):find('syntax error', 1, true), tostring(failure))
                local rows = db:query('SELECT name FROM events WHERE id = ?', {1})
                assert(rows[1].name == "it's ok")
                db:close()
                assert(not pcall(db.query, db, 'SELECT 1'))
            end)
            _G.data_result = ok and 'ok' or tostring(err)
        end)
    "#));
    app.drive_lua_tasks();
    assert_eq!(
        app.eval_lua::<String>("return _G.data_result").unwrap(),
        "ok"
    );
}

#[test]
fn exit_unload_and_state_flush_lend_the_tui_host() {
    let mut app = TestApp::builder().build();
    let expected_session_id = app.session_snapshot().id.clone();
    app.exec_lua_entry(
        r#"
            smelt.events.on("unload", function()
                _G.__shutdown_host_session = smelt.session.id()
                _G.__shutdown_resume = tostring(smelt.session.resume_argv())
            end)
            "#,
    )
    .expect("register unload handler");

    let errors = app.shutdown_lua();

    assert!(errors.is_empty(), "shutdown errors: {errors:?}");
    let values: (String, String) = app
        .eval_lua("return __shutdown_host_session, __shutdown_resume")
        .expect("read shutdown callback results");
    assert_eq!(values, (expected_session_id, "nil".to_string()));
}

#[test]
fn restart_quits_into_the_session_and_tells_unload() {
    let mut app = TestApp::builder().build();
    assert_eq!(app.restart_argv(), None);
    app.run_lua_result(
        r#"
            smelt.events.on("unload", function(ctx) _G.__shutdown_reason = ctx.kind .. ":" .. ctx.reason end)
            smelt.restart()
        "#,
    )
    .expect("restart");
    app.wait_until("the restart", |app| app.restart_argv().is_some());
    let argv = app.restart_argv().expect("restart command");
    assert_eq!(argv[1..], ["--resume".to_owned(), app.session_id()]);

    let errors = app.shutdown_lua();
    assert!(errors.is_empty(), "shutdown errors: {errors:?}");
    let reason: String = app.eval_lua("return __shutdown_reason").unwrap();
    assert_eq!(reason, "exit:restart");
}

#[test]
fn a_ui_can_withdraw_a_restart_that_waits_for_the_turn() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.run_lua("_G.restart = smelt.restart()");
    app.sync();
    app.run_lua("_G.restart:remove()");
    app.sync();

    app.finish_turn();

    assert_eq!(app.restart_argv(), None);
    assert!(!app.session.quit_is_pending());
}

#[test]
fn restart_refuses_a_session_that_is_not_saved() {
    let mut app = TestApp::builder().with_ephemeral(true).build();
    let error = app.run_session_lua("smelt.restart()").unwrap_err();
    assert!(error.contains("this session is not saved"), "{error}");
    assert_eq!(app.restart_argv(), None);
}

#[test]
fn guard_dies_when_a_scope_moves_on_or_a_newer_guard_takes_its_key() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        smelt.signal.new("guard_probe", 1)
        _G.turn_guard = smelt.guard("turn")
        local signal_guard = smelt.guard({ "session", "guard_probe" })
        local first = smelt.guard():latest("probe")
        assert(turn_guard:alive() and signal_guard:alive() and first:alive())
        smelt.signal.set("guard_probe", 2)
        assert(not signal_guard:alive())
        local second = smelt.guard():latest("probe")
        assert(second:alive() and not first:alive())
        assert(not pcall(smelt.guard, 42))
        "#,
    )
    .unwrap();
    app.start_turn(1);
    assert!(app.run_lua("assert(not turn_guard:alive())"));
}

#[test]
fn transcript_stream_rejects_edits_without_a_host_before_mutating() {
    let mut app = TestApp::builder().build();
    app.exec_lua_entry("stream = smelt.transcript.stream(smelt.buf.new(), { width = 40 })")
        .unwrap();
    app.tui
        .lua
        .lua()
        .load(
            r#"
        local ok, err = pcall(stream.width, stream, 10)
        assert(not ok and tostring(err):find("requires an active terminal UI"))
        assert(stream:width() == 40)
    "#,
        )
        .exec()
        .unwrap();
}

#[test]
fn lua_config_session_and_transcript_contracts_are_available() {
    let mut app = TestApp::builder().build();
    app.push_user_block("hello from lua api test");
    app.push_transcript_block(smelt_core::Block::Text {
        content: "assistant line".into(),
    });
    app.render_normal_to(&mut std::io::sink());

    app.run_lua_result(
        r#"
            assert(type(smelt.model.config()) == "table")

            assert(smelt.session.info().title == nil)
            smelt.session.set_title("Lua Contract Title", { slug = "lua-contract-title" })
        "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    app.run_lua_result(
        r#"
            local info = smelt.session.info()
            assert(info.slug == "lua-contract-title")
            assert(type(info.id) == "string")
            assert(info.id == smelt.session.id())
            assert(info.title == "Lua Contract Title")
            assert(type(info.artifact_dir) == "string")
            assert(type(info.tokens) == "table")
            assert(type(info.worktree) == "table")

            assert(smelt.transcript.is_empty() == false)
            assert(smelt.transcript.loaded_text():find("hello from lua api test", 1, true))
            local blocks = smelt.transcript.loaded_blocks()
            assert(#blocks >= 1)
            assert(type(blocks[1].role) == "string")
            assert(type(smelt.transcript.rows(1, 2)) == "table")

            local defaults = require("smelt.transcript.defaults")
            assert(defaults.display_count_text({ output = { metadata = { display_count = { value = 0, unit = "file" } } } }) == "0 files")
            assert(defaults.display_count_text({ output = { metadata = { display_count = { value = 1, unit = "match" } } } }) == "1 match")
            assert(defaults.display_count_text({ output = { metadata = { display_count = { value = 2, unit = "output line" } } } }) == "2 output lines")
            assert(defaults.display_count_text({}, { unit = "file" }) == "0 files")
        "#,
    )
    .unwrap();
}

#[test]
fn session_history_limit_counts_returned_rows() {
    let mut app = TestApp::builder().build();
    let tool_call = protocol::Message::assistant(
        None,
        None,
        Some(vec![protocol::ToolCall::new(
            "call_read".into(),
            protocol::FunctionCall {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        )]),
    );
    for item in protocol::history_from_messages(vec![
        user_message("u1"),
        assistant_message("a1"),
        user_message("u2"),
        tool_call,
        protocol::Message::tool("call_read".into(), "file text", false),
    ]) {
        app.session_append_history(item);
    }
    assert!(app.run_lua(
        r#"smelt.spawn(function()
            local function shape(rows)
                local out = {}
                for _, row in ipairs(rows) do out[#out + 1] = row.role .. ":" .. row.text end
                return table.concat(out, ",")
            end
            _G.conversation = shape(smelt.sessions.current():messages({ limit = 2 }).rows)
            _G.messages = shape(smelt.sessions.current():messages({ view = "full", limit = 3 }).rows)
        end)"#,
    ));
    app.drive_lua_tasks();
    assert_eq!(
        app.eval_lua::<String>("return _G.conversation").unwrap(),
        "assistant:a1,user:u2"
    );
    assert_eq!(
        app.eval_lua::<String>("return _G.messages").unwrap(),
        "user:u2,assistant:,tool:file text"
    );
}

#[test]
fn lua_model_settings_metrics_and_render_contracts_are_available() {
    let mut app = TestApp::builder().build();

    assert!(app
        .run_session_lua(
            r##"
            local model = smelt.signal.get("model")
            assert(type(model) == "string")
            local models = smelt.model.list()
            assert(type(models) == "table")
            if #models > 0 then
                assert(type(models[1].key) == "string")
                assert(type(models[1].name) == "string")
                assert(type(models[1].provider_type) == "string")
            end
            local pricing = smelt.model.pricing()
            assert(type(pricing.input) == "number")
            assert(type(pricing.output) == "number")
            assert(type(pricing.cache_read) == "number")
            assert(type(pricing.cache_write) == "number")
            assert(type(pricing.source) == "string")
            local capabilities = smelt.model.capabilities()
            assert(type(capabilities) == "table")
            assert(capabilities.max_tokens == nil or type(capabilities.max_tokens) == "number")
            assert(smelt.model.preferred("coverage") == nil)
            smelt.model.set_preferred("coverage", "test-model")
            assert(smelt.model.preferred("coverage") == "test-model")
            smelt.model.set_preferred("coverage", nil)
            assert(smelt.model.preferred("coverage") == nil)

            local original = smelt.settings.show_slug
            assert(type(original) == "boolean")
            smelt.settings.show_slug = not original
            assert(smelt.settings.show_slug == not original)
            smelt.settings.show_slug = original
            assert(type(smelt.settings.notifications) == "table")
            assert(smelt.settings.notifications.turn_end == false)
            assert(smelt.settings.notifications.method == nil)
            smelt.settings.notifications = { turn_end = false }
            smelt.settings.notifications.turn_end = true
            assert(smelt.settings.notifications.turn_end == true)
            smelt.settings.notifications = { turn_end = false }
            assert(smelt.settings.notifications.turn_end == false)
            local seen_notifications = false
            for key in pairs(smelt.settings) do
              if key == "notifications" then seen_notifications = true end
            end
            assert(seen_notifications)
            assert(not pcall(function() return smelt.settings.not_a_real_setting end))
            assert(not pcall(function() smelt.settings.show_slug = "bad" end))

            smelt.perf.clear()
            smelt.perf.set_enabled(true)
            smelt.perf.time("contract", function() end)
            local perf = smelt.perf.snapshot()
            assert(perf.enabled == true)
            assert(type(perf.durations) == "table")
            assert(type(perf.values) == "table")
            local top = smelt.perf.snapshot(1)
            assert(#top.durations <= 1 and #top.values == 0)
            smelt.perf.set_enabled(false)
            assert(smelt.perf.snapshot().enabled == false)
        "##,
        )
        .is_ok());
}

#[test]
fn every_scalar_setting_publishes_a_signal() {
    let mut app = TestApp::builder().build();
    let check = r#"
        for key, value in pairs(smelt.settings) do
          if type(value) ~= "table" then
            assert(smelt.signal.get("settings_" .. key) == value, key)
          end
        end
    "#;
    app.run_lua_result(check).expect("initial setting signals");
    app.run_lua_result("smelt.settings.show_slug = not smelt.settings.show_slug")
        .expect("toggle setting");
    app.run_lua_result(check).expect("updated setting signals");
}

#[test]
fn lua_buf_win_overlay_contracts_are_available() {
    let mut app = TestApp::builder().build();

    app.run_lua_result(
        r##"
            local ns = smelt.ns("coverage.buf_win_overlay")
            assert(type(ns) == "number", "ns returns number")

            local buf = smelt.buf.new({ name = "coverage.contract.buf", readonly = true, undo = 0 })
            assert(tostring(buf):find("Buf#", 1, true) == 1, "buf tostring")
            assert(buf:readonly() == true, "initial readonly")
            assert(buf:set_readonly(false) == buf, "readonly setter chain")
            assert(buf:readonly() == false, "readonly setter value")
            assert(buf:set_source("alpha\nβeta") == buf, "source setter chain")
            assert(buf:source() == "alpha\nβeta", "source getter")
            assert(buf:set_lines({ "one", "two" }) == buf, "lines setter chain")
            local lines = buf:lines()
            assert(#lines == 2, "line count")
            assert(lines[1] == "one", "first line")
            assert(lines[2] == "two", "second line")
            assert(buf:source() == "one\ntwo", "lines are the source")
            assert(buf:line(1) == "one", "line getter")
            assert(buf:line(0) == nil, "line zero nil")
            local mark_id = buf:mark(ns, 1, 1, { end_row = 1, end_col = 3, style = "Normal" })
            assert(type(mark_id) == "number", "mark id")
            assert(buf:clear_ns(ns) == buf, "clear ns chain")
            assert(buf:set_lines({
                { { text = "styled", style = { bold = true, fg = { 255, 0, 0 } } } },
            }) == buf, "styled chain")
            assert(type(buf:line(1)) == "string", "styled line")

            local win = smelt.win.new(buf, {
                name = "coverage.contract.win",
                surface = "selectable_text",
                wrap = false,
                scrollbar = false,
            })
            assert(tostring(win):find("Win#", 1, true) == 1)
            assert(win:buf():source() == buf:source())
            assert(win:set_cursor(2) == win)
            assert(type(win:cursor()) == "number")
            assert(win:move_cursor(-1) == win)
            assert(win:configure({ placeholder = "ghost" }) == win)
            assert(win:configure({ placeholder = false }) == win)
            assert(type(win:scroll()) == "table")
            assert(win:set_scroll(1) == win)
            assert(win:set_scroll("tail") == win)
            local key_win = smelt.prompt.win
            local win_reg = key_win:key("x", function() error("removed keymap fired") end)
            assert(win_reg:remove() == true)
            _G.coverage_replacement_hits = 0
            _G.coverage_replacement_reg = key_win:key("x", function()
                _G.coverage_replacement_hits = _G.coverage_replacement_hits + 1
            end)
            key_win:focus()

            local sizer = smelt.ui.sizer(12, 3)
            local sw, sh = sizer:size()
            assert(sw == 12 and sh == 3)
            sizer:set_size(14, 4)
            sw, sh = sizer:size()
            assert(sw == 14 and sh == 4)

            local layout = smelt.ui.frame(smelt.ui.vbox({
                { smelt.ui.frame(smelt.ui.leaf(win, { size = sizer }), { title = "Leaf" }), height = "fill" },
            }, { gap = 0 }), { title = "VBox" })
            local overlay = smelt.overlay.new({
                name = "coverage.contract.overlay",
                title = "Coverage Overlay",
                anchor = "screen_at",
                corner = "nw",
                row = 0, col = 0,
                width = 30, height = 8,
                layout = layout,
            })
            assert(tostring(overlay):find("Overlay#", 1, true) == 1)
            overlay:scope("coverage.contract", { close = function() overlay:close() end })
            assert(table.concat(smelt.keymap.active(), ",") == "prompt", "an unfocused overlay adds no scope")
        "##,
    )
    .expect("lua buf/win/overlay contracts");

    app.press(KeyCode::Char('x'));
    let replacement_hits: u32 = app
        .eval_lua("return _G.coverage_replacement_hits")
        .expect("replacement keymap hit count");
    assert_eq!(replacement_hits, 1);

    assert!(app.ui_probe().named_buf("coverage.contract.buf").is_some());
    assert!(app.ui_probe().named_win("coverage.contract.win").is_some());
    assert!(app
        .ui_probe()
        .named_overlay("coverage.contract.overlay")
        .is_some());
}

#[test]
fn lua_prompt_text_theme_work_keymap_and_vim_contracts_are_available() {
    let mut app = TestApp::builder().with_vim(true).build();

    app.run_lua_result(
        r##"
            smelt.prompt.set_text("aéz")
            assert(smelt.prompt.text() == "aéz", "prompt text roundtrip")
            assert(smelt.prompt.set_cursor(999) == #"aéz", "prompt cursor clamps")
            assert(smelt.prompt.replace_range(1, 3, "X") == 2, "prompt replace cursor")
            assert(smelt.prompt.text() == "aXz", "prompt replace snaps utf8 range")
            assert(type(smelt.prompt.win) == "userdata", "prompt win")
            assert(type(smelt.prompt.queued()) == "table", "prompt queued")
            assert(smelt.prompt.has_stash() == false, "prompt stash")

            assert(smelt.text.width("界") == 2, "wide char width")
            assert(smelt.text.line_count("a\nb") == 2, "line count")
            assert(smelt.text.slugify("Hello, Smelt!") == "hello-smelt", "slugify")
            assert(smelt.text.truncate("éx", 2) == "é", "truncate keeps utf8 boundary")
            assert(smelt.text.truncate("abcdef", 3, { keep = "tail", prefix = "…" }) == "…def", "tail truncate")
            assert(smelt.text.fit("x", 4, { align = "right", fill = "." }) == "...x", "fit right")
            assert(smelt.text.format_duration(65999) == "1m 5s", "duration")
            assert(smelt.text.format_tokens(1200) == "1.2k", "tokens")
            assert(smelt.text.format_cost(1.25) == "$1.25", "cost")

            smelt.theme.set("CoverageContract", { fg = 42, bold = true })
            local style = smelt.theme.get("CoverageContract")
            assert(style.fg == 42, "theme fg")
            assert(style.bold == true, "theme bold")
            assert(type(smelt.theme.current().light) == "boolean", "theme light")

            assert(smelt.work.is_busy() == false, "work initially idle")
            local guard = smelt.guard("turn")
            assert(guard:alive() == true, "turn guard alive")
            local busy = smelt.work.busy("coverage")
            assert(smelt.work.is_busy() == true, "work busy")
            assert(busy:remove() == true, "work remove")
            assert(smelt.work.is_busy() == false, "work idle after remove")

            local old_leader = smelt.keymap.leader()
            smelt.keymap.set_leader("<space>")
            assert(smelt.keymap.leader() == "<space>", "leader set")
            local reg = smelt.keymap.set("n", "<leader>t", function() end)
            local found = false
            for _, row in ipairs(smelt.keymap.list()) do
                if row.mode == "n" and row.chord == "<space>t" then found = true end
            end
            assert(found, "keymap listed")
            assert(reg:remove() == true, "keymap reg remove")
            assert(smelt.keymap.unset("n", "<leader>t") == false, "keymap already removed")
            smelt.keymap.set_leader(old_leader)

            assert(smelt.vim.mode() == "insert", "initial vim mode")
            smelt.vim.set_mode("normal")
            assert(smelt.vim.mode() == "normal", "vim mode set")
            smelt.vim.set_mode("insert")
        "##,
    )
    .expect("lua prompt/text/theme/work/keymap/vim contracts");

    assert_eq!(app.state().prompt_text, "aXz");
}

#[test]
fn lua_picker_permissions_notify_engine_and_ui_contracts_are_available() {
    let mut app = TestApp::builder().build();

    app.run_lua_result(
        r#"
            local size = smelt.terminal.size()
            assert(type(size.width) == "number" and type(size.height) == "number", "ui size")
            assert(type(smelt.transcript.win) == "userdata", "transcript win")
            assert(type(smelt.transcript.win) == "userdata", "transcript constant")
            assert(type(smelt.prompt.win) == "userdata", "prompt constant")

            local picker = smelt.picker.new({
                items = {
                    "one",
                    { label = "two", description = "second" },
                },
            })
            assert(type(picker:win()) == "userdata", "picker win")
            picker:close()
            assert(picker:win() == nil, "closed picker has no window")
        "#,
    )
    .expect("lua picker/ui contracts");

    app.run_session_lua(
        r#"
            smelt.permissions.allow({ tool = "bash" }, "write")
            assert(smelt.permissions.allowed({ tool = "bash" }, "read"), "approval covers lower access")
            assert(not smelt.permissions.allowed({ tool = "bash" }, "full"), "approval stops at its level")
            assert(not pcall(smelt.permissions.allow, { tool = "bash" }, "sometimes"), "approval rejects unknown access")
            assert(not pcall(smelt.permissions.allow, {}, "read"), "approval needs a target")
            assert(not pcall(smelt.permissions.allow, { tool = "bash", path = "/" }, "read"), "approval takes one target")
            smelt.permissions.allow({ path = "/approved" }, "write")
            assert(smelt.permissions.allowed({ path = "/approved/a/b" }, "write"), "path approval covers what it holds")
            assert(not smelt.permissions.allowed({ path = "/elsewhere" }, "read"), "path approval stops at its directory")
            smelt.permissions.clear()
            assert(not smelt.permissions.allowed({ tool = "bash" }, "read"), "clear drops approvals")
            assert(not smelt.permissions.allowed({ path = "/approved" }, "read"), "clear drops path approvals")

            smelt.notify.info("hello from lua contract", "coverage")
            smelt.notify.warn("careful from lua contract", "coverage")
            smelt.notify.error("error from lua contract", "coverage")
            smelt.messages.append("warn", "coverage", "logged warning")
            local last = smelt.messages.list()[#smelt.messages.list()]
            assert(last.kind == "warn" and last.summary == "logged warning", "message appended")
            assert(not pcall(smelt.messages.append, "warning", "coverage", "x"), "message kinds are strict")

            local engine = smelt.engine.state()
            assert(engine.turn_active == false and engine.paused == false, "engine idle")
            assert(type(smelt.engine.summary_prefix()) == "string", "summary prefix")
            local prep = smelt.engine.on_prepare_request(function(req, reply) reply(nil) end)
            assert(prep:remove() == true, "prepare hook remove")
            local limit = smelt.engine.on_context_limit(function(messages, reply) reply(nil) end)
            assert(limit:remove() == true, "context hook remove")
            local response = smelt.engine.on_response(function(message) return message end)
            assert(response:remove() == true, "response hook remove")
        "#,
    )
    .expect("lua permissions/notify/engine contracts");
}

#[test]
fn option_tables_reject_unknown_fields_and_wrong_types() {
    let mut app = TestApp::builder().build();
    app.run_lua_task(
        r#"
        local buf = smelt.buf.new()
        local calls = {
            ["smelt.session.set_title"] = function(o) smelt.session.set_title("t", o) end,
            ["smelt.keymap.set"] = function(o) smelt.keymap.set("n", "<C-y>", function() end, o) end,
            ["smelt.win"] = function(o) smelt.win.new(buf, o) end,
            ["smelt.fs.read"] = function(o) smelt.fs.read("missing", o) end,
            ["smelt.ui.configure"] = function(o) smelt.ui.configure("diff", o) end,
            ["smelt.ui.declare"] = function(o) smelt.ui.declare("contract", o) end,
            ["smelt.session.deliver"] = function(o)
                o.body, o.event = "text", "notice"
                smelt.session.deliver(o)
            end,
        }
        for api, call in pairs(calls) do
            local ok, err = pcall(call, { no_such_option = 1 })
            assert(not ok and tostring(err):find("unknown option", 1, true), api .. ": " .. tostring(err))
        end
        for api, call in pairs({
            ["smelt.fs.read"] = function() smelt.fs.read("missing", { max_bytes = "many" }) end,
            ["smelt.ui.configure"] = function() smelt.ui.configure("diff", { placement = 4 }) end,
            ["smelt.session.set_title"] = function() smelt.session.set_title("t", { slug = {} }) end,
        }) do
            assert(not pcall(call), api .. " accepted a wrong type")
        end
        "#,
    )
    .unwrap();
}

#[test]
fn removing_a_registration_brings_back_the_one_below_it() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local function command(name)
            for _, cmd in ipairs(smelt.cmd.list()) do
                if cmd.name == name then return cmd.description end
            end
        end
        local kinds = {
            mode = {
                register = function(text) return smelt.mode.register({ name = "read", label = text }) end,
                read = function() return smelt.mode.get("read").label end,
            },
            command = {
                register = function(text)
                    return smelt.cmd.register("help", function() end, { description = text })
                end,
                read = function() return command("help") end,
            },
            tool = {
                register = function(text)
                    return smelt.tools.register({ name = "read_file", description = text, execute = function() end })
                end,
                read = function() return smelt.tools.get("read_file").description end,
            },
        }
        for kind, it in pairs(kinds) do
            local original = assert(it.read(), kind)
            local first, second = it.register("first"), it.register("second")
            assert(it.read() == "second", kind)
            assert(first:remove() and it.read() == "second", kind)
            assert(second:remove() and it.read() == original, kind)
            assert(not second:remove(), kind)
        end
        "#,
    )
    .unwrap();
}

#[test]
fn invalid_ask_specs_raise() {
    let mut app = TestApp::builder().build();
    app.run_lua_task(
        r#"
        assert(not pcall(smelt.engine.ask, { system = "" }), "ask validates system")
        assert(not pcall(smelt.engine.ask, { inherit = true, system = "x" }), "inherit replaces system")
        assert(not pcall(smelt.engine.ask, { system = "x", with_history = true }), "history needs inherit")
        "#,
    )
    .unwrap();
}

#[test]
fn ask_returns_the_answer_and_cancelling_its_task_cancels_the_request() {
    let mut app = TestApp::builder().build();
    app.run_session_task(
        r#"
        answer, failure = smelt.engine.ask({ system = "test", question = "one" })
        "#,
    )
    .unwrap();
    let id = app.pending_ask_id().expect("pending ask");
    app.feed_one(SourceEvent::engine(
        protocol::EngineEvent::EngineAskResponse {
            id,
            message: Some(protocol::Message::assistant(
                Some(protocol::Content::text("done")),
                None,
                None,
            )),
            error: None,
        },
    ));
    app.drive_lua_tasks();
    app.run_session_lua("assert(answer.content == 'done' and failure == nil)")
        .unwrap();

    app.run_session_lua(
        r#"
        task = smelt.spawn(function()
            local ok, err = pcall(smelt.engine.ask, { system = "test", question = "two" })
            cancelled = not ok and err.kind
        end)
        "#,
    )
    .unwrap();
    app.drive_lua_tasks();
    let id = app.pending_ask_id().expect("pending ask");
    app.drain_engine_sends();
    app.run_session_lua("task:remove()").unwrap();
    app.drive_lua_tasks();
    assert!(app.drain_engine_sends().iter().any(
        |command| matches!(command, protocol::UiCommand::CancelAsk { id: sent } if *sent == id)
    ));
    assert!(app.pending_ask_id().is_none());
    app.run_session_lua("assert(cancelled == 'cancelled')")
        .unwrap();
}

#[test]
fn inherited_ask_sends_history_with_messages_only_when_asked() {
    let mut app = TestApp::builder().build();
    app.session_append_history(protocol::HistoryItem::user(protocol::Content::text("live")));
    let mut ask = |fields: &str| -> Vec<String> {
        app.run_session_task(&format!("smelt.engine.ask({{ inherit = true, {fields} }})"))
            .unwrap();
        let (_, messages) = ask_messages(app.drain_engine_sends()).remove(0);
        messages
            .iter()
            .map(|message| {
                let content = message.content.as_ref().unwrap();
                content.text_content().into_owned()
            })
            .collect()
    };
    let own = r#"messages = { { role = "user", content = "own" } }"#;
    assert_eq!(ask(r#"question = "own""#), ["live", "own"]);
    assert_eq!(ask(own), ["own"]);
    assert_eq!(ask(&format!("{own}, with_history = true")), ["live", "own"]);
}

#[test]
fn row_projection_validates_the_target_and_draw_range() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        local function unexpected() error('unexpected renderer') end
        for _, win in ipairs({ smelt.prompt.win, smelt.transcript.win }) do
            local ok, err = pcall(win.project_rows, win, 10, unexpected)
            assert(not ok and tostring(err):find('custom window'))
        end
        local buf = smelt.buf.new()
        local win = smelt.win.new(buf, { surface = 'list' })
        local ok, err = pcall(win.project_rows, win, 10, function(first, last)
            assert(first == 1 and last == 10)
            buf:set_lines({ 'too short' })
        end)
        assert(not ok and tostring(err):find('one buffer line'))
        win:project_rows(1, function() win:close() end)
        assert(not pcall(win.project_rows, win, 1, unexpected))
    "#,
    )
    .unwrap();
}

#[test]
fn notice_events_keep_origin_and_repeats_independent_of_message_history() {
    let mut app = TestApp::builder().build();
    app.run_lua_result(
        r#"
        deliveries = {}
        smelt.events.on('notice', function(n)
            if n.source == 'test-plugin' then deliveries[#deliveries + 1] = n end
        end)
        for _ = 1, 2 do smelt.notify.warn('one\ntwo', 'test-plugin') end
        smelt.messages.append('info', 'test-plugin', 'log only')
    "#,
    )
    .unwrap();
    app.render_silent();
    app.run_lua_result(
        r#"
        assert(#deliveries == 2, #deliveries)
        for _, n in ipairs(deliveries) do
            assert(n.kind == 'warn' and n.body == 'one\ntwo' and not n.sticky)
        end
        local entries = smelt.messages.list()
        assert(entries[#entries - 1].count == 2)
    "#,
    )
    .unwrap();
}

#[test]
fn showing_and_expiring_a_notice_preserves_user_escape_bindings() {
    let mut app = TestApp::builder().with_vim(false).build();
    app.run_lua_result(
        r#"
        _G.escapes = 0
        smelt.keymap.set('', '<Esc>', function() escapes = escapes + 1 end, {scope = 'prompt'})
    "#,
    )
    .unwrap();
    app.notify_error("temporary".into());
    app.press(KeyCode::Esc);
    assert_eq!(app.eval_lua::<i64>("return escapes"), Ok(1));
    app.feed_one(SourceEvent::Tick(5001));
    app.tick_timers();
    assert!(app.toast().is_none());
    app.press(KeyCode::Esc);
    assert_eq!(app.eval_lua::<i64>("return escapes"), Ok(2));
}

#[test]
fn a_plugin_can_replace_toasts_without_changing_message_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("init.lua"), r#"
        smelt.notify.toasts:remove()
        smelt.events.on('notice', function(n)
            local label = smelt.ui.text({ text = n.source .. ': ' .. n.body })
            smelt.overlay.new({ layout = smelt.ui.leaf(label), anchor = 'dock_top', width = '100%', height = 1, modal = false, border = false })
        end)
    "#).unwrap();
    let mut app = TestApp::builder().with_config_dir(tmp.path()).build();
    app.notify_error("custom alert".into());
    let frame = app.render_to_frame();
    assert!(
        frame.rows[0].contains("smelt: custom alert"),
        "{}",
        frame.text()
    );
    assert_eq!(frame.text().matches("custom alert").count(), 1);
    assert!(app.notification_win().is_none());
    assert_eq!(app.lua_message_count("custom alert"), 1);
    app.feed_one(SourceEvent::Tick(5001));
    app.tick_timers();
    assert!(app.render_to_frame().rows[0].contains("custom alert"));
}

#[test]
fn removing_spawn_reg_exposes_cancellation_and_cleans_the_task() {
    let mut app = TestApp::builder().build();
    let baseline = app.lua_probe().core_shared().tasks.lock().unwrap().len();
    assert!(app
        .lua_probe()
        .core_shared()
        .task_inbox
        .lock()
        .unwrap()
        .is_empty());

    assert!(app.run_lua(
        r#"
            _G.cancel_observed = false
            _G.cancel_finished = false
            _G.cancel_reg = smelt.spawn(function()
                local ok, err = pcall(function() smelt.sleep(60000) end)
                _G.cancel_observed = not ok and err.kind == "cancelled"
                _G.cancel_finished = true
            end)
            "#,
    ));
    app.drive_lua_tasks_once();
    assert_eq!(
        app.lua_probe().core_shared().tasks.lock().unwrap().len(),
        baseline + 1
    );

    assert!(app.run_lua("_G.cancel_reg:remove()"));
    assert_eq!(app.drive_lua_tasks_once(), 0);
    assert!(app.eval_lua::<bool>("return _G.cancel_observed").unwrap());
    assert!(app.eval_lua::<bool>("return _G.cancel_finished").unwrap());
    assert_eq!(
        app.lua_probe().core_shared().tasks.lock().unwrap().len(),
        baseline
    );
    assert!(app
        .lua_probe()
        .core_shared()
        .task_inbox
        .lock()
        .unwrap()
        .is_empty());
}

#[test]
fn lua_stdlib_leaves_files_and_processes_to_smelt() {
    let mut app = TestApp::builder().build();
    let present: String = app
        .eval_lua(
            r#"
            local present = {}
            for _, name in ipairs({ "io.open", "io.lines", "io.input", "io.output", "io.read",
                "io.close", "io.popen", "io.tmpfile", "io.stdin", "os.remove", "os.rename",
                "os.tmpname" }) do
              local lib, key = name:match("(%w+)%.(%w+)")
              if _G[lib][key] ~= nil then present[#present + 1] = name end
            end
            assert(type(io.write) == "function" and io.stdout and io.stderr)
            return table.concat(present, ",")
            "#,
        )
        .unwrap();
    assert_eq!(present, "");
}

#[test]
fn signal_api_reads_sets_and_subscribes_to_values() {
    let mut app = TestApp::builder().build();

    assert!(app.run_lua(
        r#"
        _G.initial_work_state = smelt.signal.get("work_state")
        smelt.signal.on("work_state", function(value, previous)
            _G.signal_transition = previous .. "->" .. value
        end)
        smelt.signal.set("work_state", "testing")
        "#
    ));
    app.drain_signals_pending();

    let globals = app.lua_probe().lua.globals();
    assert_eq!(
        globals.get::<String>("initial_work_state").ok().as_deref(),
        Some("idle")
    );
    assert_eq!(
        globals.get::<String>("signal_transition").ok().as_deref(),
        Some("idle->testing")
    );
}

#[test]
fn events_deliver_payload_to_handlers() {
    let mut app = TestApp::builder().build();

    assert!(app.run_lua(
        r#"
        smelt.events.on("plugin:tick", function(payload)
            _G.tick_payload = payload.value
        end)
        smelt.events.on("tool_start", function(payload, event)
            _G.tool_start_seen = event .. ":" .. payload.tool .. ":" .. payload.args.command
        end)
        smelt.events.emit("plugin:tick", { value = 7 })
        "#
    ));
    app.start_turn(1);
    app.tool_started(
        "call-1",
        "bash",
        [("command".to_string(), serde_json::json!("ls"))].into(),
    );
    app.drain_signals_pending();

    let globals = app.lua_probe().lua.globals();
    assert_eq!(globals.get::<i64>("tick_payload").ok(), Some(7));
    assert_eq!(
        globals.get::<String>("tool_start_seen").ok().as_deref(),
        Some("tool_start:bash:ls")
    );
}

#[test]
fn signal_and_event_lists_share_one_handler_and_reg() {
    let mut app = TestApp::builder().build();

    assert!(app.run_lua(
        r#"
        _G.seen = {}
        smelt.signal.new("plugin:a", 0)
        smelt.signal.new("plugin:b", 0)
        local signals = smelt.signal.on({ "plugin:a", "plugin:b" }, function(value, _, name)
            table.insert(_G.seen, name .. "=" .. value)
        end)
        local events = smelt.events.on({ "plugin:x", "plugin:y" }, function(payload, name)
            table.insert(_G.seen, name .. "=" .. payload)
        end)
        smelt.signal.set("plugin:a", 1)
        smelt.signal.set("plugin:b", 2)
        smelt.events.emit("plugin:x", 3)
        smelt.events.emit("plugin:y", 4)
        _G.remove_all = function()
            signals:remove()
            events:remove()
            smelt.signal.set("plugin:a", 5)
            smelt.events.emit("plugin:x", 6)
        end
        "#
    ));
    app.drain_signals_pending();
    assert!(app.run_lua("remove_all()"));
    app.drain_signals_pending();

    let seen: Vec<String> = app.eval_lua("return seen").expect("seen");
    assert_eq!(
        seen,
        ["plugin:a=1", "plugin:b=2", "plugin:x=3", "plugin:y=4"]
    );
}

#[test]
fn signal_and_events_apis_reject_misuse() {
    let mut app = TestApp::builder().build();

    assert!(app.run_lua(
        r#"
        smelt.events.on("plugin:tick", function() end)
        smelt.signal.new("plugin:level", 1)

        local function rejects(fn, needle)
            local ok, err = pcall(fn)
            assert(not ok, "expected an error mentioning " .. needle)
            assert(tostring(err):find(needle, 1, true), tostring(err))
        end

        rejects(function() smelt.signal.get("plugin:tick") end, "is an event")
        rejects(function() smelt.signal.set("turn_start", 1) end, "is an event")
        rejects(function() smelt.signal.on("turn_end", function() end) end, "is an event")
        rejects(function() smelt.signal.new("plugin:tick", 0) end, "is an event")
        rejects(function() smelt.signal.set("plugin:typo", 1) end, "is not declared")
        rejects(function() smelt.signal.on("plugin:typo", function() end) end, "is not declared")

        rejects(function() smelt.events.on("plugin:level", function() end) end, "is a state signal")
        rejects(function() smelt.events.emit("mode", "plan") end, "is a state signal")
        rejects(function() smelt.events.emit("turn_start", {}) end, "is a built-in event")
        rejects(function() smelt.events.emit("ready", { kind = "launch" }) end, "is a built-in event")

        assert(smelt.signal.get("plugin:level") == 1)
        "#
    ));
}

#[test]
fn lua_tool_watchdog_timeout_is_reported_only_as_tool_result() {
    let mut app = TestApp::builder().build();
    app.start_turn(1);
    app.run_session_lua(
        r#"
        smelt.tools.register({
            name = "watchdog_timeout_probe",
            description = "wait past the tool watchdog",
            parameters = { type = "object", properties = {} },
            watchdog = { timeout_ms = 100 },
            execute = function()
                smelt.sleep(1000)
                return "unexpected completion"
            end,
        })
        "#,
    )
    .expect("register timeout probe");

    app.feed_one(SourceEvent::engine(EngineEvent::ToolDispatch {
        request_id: 41,
        invocation_id: protocol::InvocationId::new(41),
        call_id: "watchdog-timeout".into(),
        tool_name: "watchdog_timeout_probe".into(),
        args: std::collections::HashMap::new(),
    }));
    app.feed_one(SourceEvent::Tick(101));
    app.feed_one(SourceEvent::LuaWakeup);

    assert!(app.actions().iter().any(|action| matches!(
        action,
        Action::EngineSend(command)
            if matches!(
                command.as_ref(),
                protocol::UiCommand::ToolResult {
                    request_id: 41,
                    call_id,
                    outcome:
                        protocol::ToolOutcome {
                            content,
                            is_error: true,
                            ..
                        },
                    ..
                } if call_id == "watchdog-timeout" && content.contains("timed out after 0.1s")
            )
    )));
    assert!(
        app.toast().is_none(),
        "tool timeout also opened a notification: {:?}",
        app.toast()
    );
}

fn lua_sources(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !path.ends_with("_meta") {
                lua_sources(&path, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "lua") {
            let source = std::fs::read_to_string(&path).unwrap();
            out.push((path.display().to_string(), source));
        }
    }
}

/// `smelt.extend` accepts every documented point, so one that nothing declares
/// would never run.
#[test]
fn bundled_lua_declares_every_extension_point() {
    let app = TestApp::builder().build();
    let internal = smelt_core::lua::module::internal_api_root(app.tui.lua.lua()).unwrap();
    let literals = |alias: &str| -> Vec<String> {
        let read: mlua::Function = internal.get("literals").unwrap();
        read.call(alias).unwrap()
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut sources = Vec::new();
    lua_sources(&root.join("runtime/lua/smelt"), &mut sources);
    let mut points: Vec<String> = sources
        .iter()
        .flat_map(|(_, source)| source.split("extension_point(\"").skip(1))
        .filter_map(|rest| rest.split_once("\",").map(|(name, _)| name.to_owned()))
        .chain(
            literals("smelt.transcript.RendererPart")
                .iter()
                .map(|part| format!("transcript.{part}")),
        )
        .collect();
    let mut documented = literals("smelt.ExtensionPoint");
    points.sort();
    documented.sort();
    assert_eq!(points, documented);
}

/// A misspelled or moved name is nil, which Lua only reports when that line
/// runs.
#[test]
fn bundled_lua_names_only_functions_that_exist() {
    let app = TestApp::builder().build();
    let lua = app.tui.lua.lua();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut sources = Vec::new();
    lua_sources(&root.join("runtime/lua/smelt"), &mut sources);
    lua_sources(&root.join("docs/lua-examples"), &mut sources);
    let internal = smelt_core::lua::module::internal_api_root(lua).unwrap();
    let missing: Vec<String> = lua
        .load(
            r#"
            local sources, internal = ...
            local roots = { smelt = smelt, __smelt_internal = internal }
            -- Only published builds have a place in `main`.
            local optional = { ["smelt.build.order"] = true }
            local missing = {}
            for _, source in ipairs(sources) do
                local path, text = source[1], source[2]
                text = text:gsub('"[^"\n]*"', '""'):gsub("%-%-[^\n]*", ""):gsub("'[^'\n]*'", "''")
                -- `local ui = smelt.ui` at the top of a file.
                local aliases = {}
                for alias, name in ("\n" .. text):gmatch("\nlocal ([%w_]+) = ([%w_]+[%w_.]*)%s*%f[\n%z]") do
                    if roots[name:match("^[^.]+")] then aliases[alias] = name end
                end
                for used in text:gmatch("%f[%w_.][%w_]+%.[%w_.]+") do
                    local first, rest = used:match("^([^.]+)(.*)$")
                    local name = (aliases[first] or first) .. rest
                    local value = roots[name:match("^[^.]+")]
                    -- A setting without a default is nil until it is set.
                    if value and not name:find("^smelt%.settings%.") then
                        for part in name:gmatch("%.([%w_]+)") do
                            if type(value) ~= "table" then break end
                            value = value[part]
                        end
                        if value == nil and not optional[name] then missing[#missing + 1] = path .. ": " .. used end
                    end
                end
            end
            return missing
            "#,
        )
        .call((
            sources
                .into_iter()
                .map(|(path, source)| vec![path, source])
                .collect::<Vec<_>>(),
            internal,
        ))
        .unwrap();
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}
