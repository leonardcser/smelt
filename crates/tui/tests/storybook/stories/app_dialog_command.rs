//! Slash-command-driven dialogs and overlays. Each story seeds
//! whatever state the command reads (turns, permission rules,
//! persisted sessions, messages) and then calls
//! `AppStoryCtx::run_command`, which goes through the real
//! `smelt.cmd.run` → command handler → `smelt.spawn` →
//! `dialog:wait()` flow. The coroutine yields while the dialog is open;
//! that's what we snapshot.
//!
//! `ask_user_question_dialog` is the lone tool-driven entry: the
//! dialog is opened from inside the tool's `execute` callback via a
//! real `ToolDispatch` engine event.

use protocol::EngineEvent;
use serde_json::json;

use crate::app_story;
use crate::storybook::app_ctx::AppStoryCtx;
use crate::storybook::args;

fn open_ask_user_question_dialog(ctx: &mut AppStoryCtx) {
    ctx.engine(EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(1),
        request_id: 1,
        call_id: "aq-1".into(),
        tool_name: "ask_user_question".into(),
        args: args([(
            "questions",
            json!([{
                "header": "Auth method",
                "question": "Which authentication method should I use?",
                "options": [
                    { "label": "OAuth",     "description": "redirect to provider login" },
                    { "label": "API key",   "description": "paste a secret token" },
                    { "label": "Anonymous", "description": "skip auth entirely" },
                ],
                "multiSelect": false,
            }]),
        )]),
    });
}

app_story!(composed_dialog_picker_views, |ctx| {
    ctx.set_viewport(64, 20);
    ctx.run_lua(r#"
        smelt.ui.source("dialog", "frame", function(ctx)
            return smelt.ui.frame(ctx.parts.body, {
                border = "rounded", padding = 1, title = ctx.data.title,
            })
        end)
        local input = smelt.input.new({
            placeholder = "filter checks", pad_left = 1, pad_right = 1, scrollbar = false,
        })
        local list = smelt.list.new({
            surface = "list_inert",
            items = { { label = "tests", detail = "workspace" }, { label = "lint", detail = "warnings denied" } },
            render = function(item)
                return { spans = {
                    { text = "◆ " .. item.label, style = "SmeltAccent" },
                    { text = "  " .. item.detail, style = { dim = true } },
                } }
            end,
        })
        smelt.dialog.new({
            title = " choose a check ", height = 8,
            panels = { { input:win(), height = 1 }, { list:win(), height = "fill" } },
            focus = input:win(),
        })
    "#);
    ctx.run_lua("assert(smelt.dialog.current())");
    ctx.assert_snapshot_named("picker");
    ctx.run_lua(r#"
        smelt.dialog.current():close()
        require("smelt.modal").open({
            title = " run checks ", lines = { "Use the same chrome around a centered action modal." },
            actions = { { label = "run", value = "run" }, { label = "cancel", value = "cancel" } },
        })
    "#);
    ctx.assert_snapshot_named("centered");
});

app_story!(context_grid, |ctx| {
    ctx.set_viewport(80, 26);
    ctx.run_lua(
        r#"
        smelt.settings.show_tips = false
        context_window = 32000
        smelt.session.status = function() return { context = { window = context_window } } end
        smelt.session.context_breakdown = function()
            return { system_bytes = 16000, tool_bytes = 16000, history_bytes = 48000,
                sections = {
                    { kind = 'system', name = 'Base system prompt', bytes = 4000 },
                    { kind = 'skills', name = 'Skill catalog', bytes = 2000 },
                    { kind = 'instructions', name = 'AGENTS.md instructions', bytes = 8000 },
                    { kind = 'plugins', name = 'Extension guidance', bytes = 2000 },
                } }
        end
    "#,
    );
    ctx.run_command("context");
    ctx.assert_snapshot();
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.set_viewport(48, 26);
    ctx.run_command("context");
    ctx.assert_snapshot_named("narrow");
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.run_lua("context_window = 16000");
    ctx.run_command("context");
    ctx.assert_snapshot_named("overfull");
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.run_lua("context_window = nil");
    ctx.run_command("context");
    ctx.assert_snapshot_named("unknown_window");
});

app_story!(help_overlay, |ctx| {
    // `/help` opens a centered overlay (not a dialog) built from the
    // keymap scopes around focus. The overlay snapshot captures the
    // production layout (accented labels, section gaps, centered
    // skills-sized overlay).
    ctx.set_viewport(60, 18);
    ctx.run_lua("smelt.settings.show_tips = false");
    ctx.run_command("help");
    ctx.assert_snapshot();
});

app_story!(diff_overlay, |ctx| {
    ctx.set_viewport(110, 28);
    ctx.run_lua(r#"
        local patch = 'diff --git a/src/parser.rs b/src/parser.rs\n@@ -1,22 +1,22 @@\n'
          .. string.rep(' unchanged context\n', 20)
          .. '-let value = parse(input);\n+let value = parse_checked(input)?;\n value\n'
          .. 'diff --git a/tests/parser.rs b/tests/parser.rs\nnew file mode 100644\n@@ -0,0 +1,3 @@\n+#[test]\n+fn rejects_invalid_input() {\n+    assert!(parse_checked("bad").is_err());\n'
        smelt.git.diff = function() return { branch = 'feature/parser', diff = smelt.diff.parse(patch) } end
    "#);
    ctx.run_command("diff");
    ctx.wait_for_document("smelt.diff.status.preview");
    ctx.assert_snapshot();
});

app_story!(diff_overlay_grouped, |ctx| {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-qb", "main"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(dir.path().join("parser.rs"), "let strict = false;\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    std::fs::write(dir.path().join("parser.rs"), "let strict = true;\n").unwrap();
    git(&["add", "."]);
    std::fs::write(dir.path().join("parser.rs"), "let strict = configured();\n").unwrap();
    std::fs::write(dir.path().join("test.rs"), "assert!(strict);\n").unwrap();
    ctx.set_viewport(110, 34);
    let cwd = serde_json::to_string(&dir.path().to_str().unwrap()).unwrap();
    ctx.run_lua(&format!(
        "local load = smelt.git.diff
        smelt.git.diff = function() return load({{cwd = {cwd}}}) end"
    ));
    ctx.run_command("diff");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ctx.frame_text().contains("configured()") {
        assert!(std::time::Instant::now() < deadline, "{}", ctx.frame_text());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        ctx.pump_lua();
    }
    ctx.wait_for_document("smelt.diff.status.preview");
    ctx.assert_snapshot();
    // Focus starts on the files sidebar, so this widens it.
    for _ in 0..3 {
        ctx.press_key(
            crossterm::event::KeyCode::Char('w'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        ctx.press_char('>');
    }
    // Resize handlers move the header joint once the wider split is painted.
    ctx.settle_frame();
    ctx.wait_for_document("smelt.diff.status.preview");
    ctx.assert_snapshot_named("resized");
});

app_story!(diff_overlay_refresh, |ctx| {
    ctx.set_viewport(100, 24);
    ctx.run_lua(r#"
        local patch = 'diff --git a/parser.rs b/parser.rs\n@@ -1 +1 @@\n-let strict = false;\n+let strict = true;\n'
        smelt.git.diff = function()
            while refresh_blocked do smelt.sleep(1) end
            if refresh_error then return nil, refresh_error end
            return {diff = smelt.diff.parse(patch)}
        end
    "#);
    ctx.run_command("diff");
    ctx.wait_for_document("smelt.diff.status.preview");
    ctx.run_lua("refresh_blocked = true");
    ctx.press_char('r');
    ctx.assert_snapshot_named("refreshing");
    ctx.run_lua("refresh_error = 'repository temporarily unavailable'; refresh_blocked = false");
    ctx.advance_time(2);
    ctx.pump_lua();
    assert!(ctx.frame_text().contains("stale"));
    ctx.assert_snapshot_named("stale");
});

app_story!(diff_overlay_empty, |ctx| {
    ctx.set_viewport(80, 20);
    ctx.run_lua("smelt.git.diff = function() return {diff = smelt.diff.parse('')} end");
    ctx.run_command("diff");
    ctx.assert_snapshot();
});

app_story!(diff_overlay_narrow, |ctx| {
    ctx.set_viewport(60, 18);
    ctx.run_lua(r#"
        smelt.git.diff = function() return { branch = 'main', diff = smelt.diff.parse('diff --git a/界.lua b/界.lua\n@@ -1 +1 @@\n-old\n+new\n') } end
    "#);
    ctx.run_command("diff");
    ctx.wait_for_document("smelt.diff.status.preview");
    ctx.assert_snapshot();
});

app_story!(stats_dialog, |ctx| {
    ctx.set_viewport(70, 12);
    ctx.run_command("stats");
    ctx.wait_for_text("no usage recorded yet");
    ctx.assert_snapshot();
});

app_story!(ps_dialog_list_and_details_wrap_command, |ctx| {
    ctx.set_viewport(70, 22);
    ctx.run_lua(
        r#"
        local command = "ls -ld /Users/leo/.dotfiles; realpath /Users/leo/.dotfiles 2>/dev/null || true; cd /Users/leo/dev/rust/smelt && cargo test -p smelt-tui"
        local row = { id = "proc_123", pid = 4242, command = command, elapsed_ms = 125000, running = true }
        smelt.process.list = function() return { row } end
        smelt.process.output = function()
          return { text = "running tests...\n", running = true, pid = 4242, elapsed_ms = 125000 }
        end
        smelt.process.stop = function() end
        "#,
    );
    ctx.run_command("ps");
    ctx.assert_snapshot();
    ctx.press_enter();
    ctx.assert_snapshot();
});

app_story!(ps_dialog_navigation, |ctx| {
    ctx.set_viewport(70, 22);
    ctx.run_lua(
        r#"
        local rows = {
          { id = "proc_1", command = "first command", elapsed_ms = 1000, running = true },
          { id = "proc_2", command = "second command", elapsed_ms = 2000, running = true },
          { id = "proc_3", command = "third command", elapsed_ms = 3000, running = true },
        }
        smelt.process.list = function() return rows end
        smelt.process.output = function(id)
          opened_process = id
          return { text = "logs", running = true }
        end
        smelt.process.stop = function(id)
          killed_process = id
          for i, row in ipairs(rows) do
            if row.id == id then table.remove(rows, i); break end
          end
        end
    "#,
    );
    ctx.run_command("ps");
    ctx.press_key(
        crossterm::event::KeyCode::Char('j'),
        crossterm::event::KeyModifiers::CONTROL,
    );
    ctx.press_key(
        crossterm::event::KeyCode::Char('k'),
        crossterm::event::KeyModifiers::CONTROL,
    );
    ctx.press_enter();
    ctx.run_lua("assert(opened_process == 'proc_1', tostring(opened_process))");
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    assert!(!ctx.frame_text().contains("filter jobs"));
    ctx.press_char('j');
    ctx.press_char('j');
    ctx.press_char('k');
    ctx.press_enter();
    ctx.run_lua("assert(opened_process == 'proc_2', tostring(opened_process))");
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.press_key(
        crossterm::event::KeyCode::Char('r'),
        crossterm::event::KeyModifiers::CONTROL,
    );
    let frame = ctx.frame_text();
    assert!(frame.contains("x stop"), "{frame}");
    ctx.press_key(
        crossterm::event::KeyCode::Char('x'),
        crossterm::event::KeyModifiers::CONTROL,
    );
    ctx.run_lua("assert(killed_process == 'proc_2', tostring(killed_process))");
    assert!(!ctx.frame_text().contains("second command"));
    ctx.press_enter();
    ctx.run_lua("assert(opened_process == 'proc_3', tostring(opened_process))");
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.press_char('d');
    ctx.press_char('d');
    ctx.run_lua("assert(killed_process == 'proc_3', tostring(killed_process))");
    ctx.press_key(
        crossterm::event::KeyCode::Char('d'),
        crossterm::event::KeyModifiers::ALT,
    );
    let frame = ctx.frame_text();
    assert!(frame.contains("no background processes"), "{frame}");
    ctx.run_lua("killed_process = nil; opened_process = nil");
    ctx.press_key(
        crossterm::event::KeyCode::Char('d'),
        crossterm::event::KeyModifiers::ALT,
    );
    ctx.press_char('j');
    ctx.press_char('k');
    ctx.press_enter();
    ctx.run_lua("assert(killed_process == nil and opened_process == nil)");
    ctx.press_char('q');
    assert!(!ctx.frame_text().contains("(no jobs)"));
});

app_story!(messages_dialog_empty, |ctx| {
    // `/messages` with zero entries - the dialog shows the placeholder
    // body. Pins the empty-state branch in `format_lines`.
    ctx.set_viewport(70, 12);
    ctx.run_command("messages");
    ctx.assert_snapshot();
});

app_story!(messages_dialog_with_entries, |ctx| {
    // `/messages` after seeding two entries through the real
    // `smelt.messages.append` path so the dialog renders the
    // production multi-entry layout (kind+source header line then
    // 2-space indented body).
    ctx.set_viewport(70, 14);
    ctx.run_lua(
        r#"
        smelt.messages.append("error", "parser", "first error message")
        smelt.messages.append("warn",  "renderer", "second warning")
        "#,
    );
    ctx.run_command("messages");
    ctx.assert_snapshot();
});

app_story!(rewind_dialog, |ctx| {
    ctx.set_viewport(60, 16);
    // /rewind reads `smelt.session.turns()`. Seed three user turns so
    // the real dialog handler builds a non-empty option list and the
    // snapshot captures the production rendering (numbered prefixes
    // dim, current marker, default focus on the last entry).
    ctx.push_user_turn("write the parser");
    ctx.push_user_turn("add the renderer");
    ctx.push_user_turn("wire up the CLI flag");
    ctx.run_command("rewind");
    ctx.assert_snapshot();
});

app_story!(rewind_dialog_long_messages, |ctx| {
    ctx.set_viewport(60, 20);
    ctx.push_user_turn("write the parser and handle invalid input with helpful error messages");
    ctx.push_user_turn(
        "add the renderer and keep every wrapped continuation aligned with its message",
    );
    ctx.push_user_turn("wire up the CLI flag and document the expected behavior for new users");
    ctx.run_command("rewind");

    let frame = ctx.frame_text();
    let dialog = frame.split("─ rewind ").nth(1).expect("rewind dialog");
    assert!(dialog.contains("1. write the parser"), "{frame}");
    assert!(dialog.contains("4. now · keep every turn"), "{frame}");
    assert_eq!(
        dialog.lines().filter(|line| line.ends_with('…')).count(),
        3,
        "{frame}"
    );
    ctx.assert_snapshot();
    ctx.press_key(
        crossterm::event::KeyCode::Up,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.assert_snapshot_named("selected");
});

app_story!(rewind_dialog_unicode_narrow, |ctx| {
    ctx.set_viewport(32, 12);
    ctx.push_user_turn("render 界界界 and e\u{301} without splitting characters");
    ctx.push_user_turn("preserve the full input\nincluding the second line");
    ctx.run_command("rewind");
    ctx.press_char('1');
    ctx.assert_snapshot();
});

app_story!(worktree_status_dialog, |ctx| {
    ctx.set_viewport(70, 18);
    ctx.run_lua(
        r#"
        local info = smelt.session.info()
        info.worktree = { managed = true, name = "api-cleanup", branch = "api-cleanup", project = "acme",
          path = "/work/acme/.worktrees/api-cleanup" }
        smelt.session.info = function() return info end
        smelt.os.cwd = function() return "/work/acme/.worktrees/api-cleanup" end
        smelt.picker.new = function()
          return { wait = function() return { action = "enter", item = { action = "status" } } end }
        end
        "#,
    );
    ctx.run_command("worktree");
    ctx.wait_for_text("managed");
    ctx.assert_snapshot();
});

app_story!(btw_dialog_with_answer, |ctx| {
    ctx.set_viewport(70, 16);
    ctx.use_test_model();
    // /btw spawns a coroutine that calls `smelt.engine.ask` and then
    // opens a dialog. With no real engine task, the ask sits
    // pending. We harvest the pending ask id from `ask_callbacks` and
    // synthesise an `EngineAskResponse` so the dialog body renders the
    // completed markdown answer - the steady state users see once the side
    // question completes.
    ctx.push_user_turn("how do I render a buffer?");
    ctx.push_assistant_text("Call `buf:lines(...)` or set `buf:source(text)`.");
    ctx.run_command("btw what is the difference between source and lines?");
    let ask_id = ctx.pending_ask_id().expect("/btw registered ask callback");
    ctx.engine(EngineEvent::EngineAskResponse {
        id: ask_id,
        message: Some(protocol::Message::assistant(
            Some(protocol::Content::text(
                "`buf:source(text)` replaces the whole buffer with a single string and reparses; "
                    .to_string()
                    + "`buf:lines(...)` overwrites the row array directly without reparsing. Use "
                    + "`source` for markdown/code where formatting depends on the whole text, "
                    + "`lines` for list/picker buffers that are already shaped row-by-row.",
            )),
            None,
            None,
        )),
        error: None,
    });
    ctx.assert_snapshot();
    ctx.set_viewport(40, 18);
    ctx.settle_frame();
    ctx.assert_snapshot_named("narrow");
});

app_story!(btw_dialog_follow_up, |ctx| {
    use crossterm::event::{KeyCode, KeyModifiers};
    ctx.set_viewport(70, 24);
    ctx.use_test_model();
    ctx.push_user_turn("how do I render a buffer?");
    ctx.push_assistant_text("Call `buf:lines(...)` or set `buf:source(text)`.");
    ctx.run_command("btw which one is faster?");
    let answer = |ctx: &mut AppStoryCtx, text: &str| {
        let id = ctx.pending_ask_id().expect("/btw registered ask callback");
        ctx.engine(EngineEvent::EngineAskResponse {
            id,
            message: Some(protocol::Message::assistant(
                Some(protocol::Content::text(text)),
                None,
                None,
            )),
            error: None,
        });
    };
    answer(ctx, "`lines`, since nothing is parsed.");
    ctx.press_key(KeyCode::Tab, KeyModifiers::NONE);
    for ch in "by how much?".chars() {
        ctx.press_key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    ctx.assert_snapshot_named("typed");
    ctx.press_key(KeyCode::Enter, KeyModifiers::NONE);
    ctx.assert_snapshot_named("sent");
    answer(ctx, "About 3x for a long buffer.");
    ctx.assert_snapshot_named("answered");
});

app_story!(btw_dialog_streaming_answer, |ctx| {
    ctx.set_viewport(70, 22);
    ctx.use_test_model();
    // EngineAskDelta -> Lua on_delta -> smelt.transcript.stream -> dialog buffer.
    ctx.push_user_turn("how do I render a buffer?");
    ctx.push_assistant_text("Call `buf:lines(...)` or set `buf:source(text)`.");
    ctx.run_command("btw show me a tiny rust example");
    ctx.assert_snapshot();

    let ask_id = ctx.pending_ask_id().expect("/btw registered ask callback");
    ctx.engine(EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "Here is `".into(),
    });
    ctx.engine(EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "inline".into(),
    });
    ctx.engine(EngineEvent::EngineAskDelta {
        id: ask_id,
        delta: "` and a block:\n\n```rust\nfn main() {\n".into(),
    });
    ctx.finish_stream_reveal();
    ctx.assert_snapshot();

    let final_text =
        "Here is `inline` and a block:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```";
    ctx.engine(EngineEvent::EngineAskResponse {
        id: ask_id,
        message: Some(protocol::Message::assistant(
            Some(protocol::Content::text(final_text)),
            None,
            None,
        )),
        error: None,
    });
    ctx.assert_snapshot();
});

app_story!(btw_dialog_streams_table_in_tiny_deltas, |ctx| {
    ctx.set_viewport(70, 18);
    ctx.use_test_model();
    ctx.push_user_turn("show table output");
    ctx.push_assistant_text("Tables should stream without raw delimiter frames.");
    ctx.run_command("btw show a tiny table");

    let ask_id = ctx.pending_ask_id().expect("/btw registered ask callback");
    for ch in "| A | B |\n|---|---|\n| 1 | 2 |\n".chars() {
        ctx.engine(EngineEvent::EngineAskDelta {
            id: ask_id,
            delta: ch.to_string(),
        });
        let frame = ctx.frame_text();
        let rows: Vec<&str> = frame.lines().collect();
        assert!(
            !rows.iter().any(|row| row.contains("---")),
            "frame: {frame}"
        );
        assert!(!rows.iter().any(|row| row.trim() == "|"), "frame: {frame}");
    }

    ctx.finish_stream_reveal();
    let frame = ctx.frame_text();
    assert!(frame.contains("A") && frame.contains("B"), "frame: {frame}");
    assert!(frame.contains("1") && frame.contains("2"), "frame: {frame}");
});

app_story!(ask_user_question_dialog, |ctx| {
    ctx.set_viewport(80, 22);
    // ask_user_question's `execute` opens a dialog and waits on it; driving
    // a real `ToolDispatch` event makes the tool registry run that
    // execute on the task runtime. The coroutine yields in
    // `dialog:wait()`; pumping `LuaWakeup` events lets it advance to the
    // yield. The snapshot then captures the production dialog (header
    // = question, markdown panel, options panel, free-text "Other").
    open_ask_user_question_dialog(ctx);
    // Coroutine has yielded in `dialog:wait()`; render captures it.
    ctx.assert_snapshot();
});

app_story!(ask_user_question_wrapped_options, |ctx| {
    ctx.set_viewport(46, 26);
    ctx.engine(EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(1),
        request_id: 1,
        call_id: "aq-wrapped".into(),
        tool_name: "ask_user_question".into(),
        args: args([("questions", json!([{
            "header": "Auth method",
            "question": "Which authentication method should we use for browser sign-in and automated clients?",
            "options": [
                {"label": "Browser sign-in", "description": "Redirect to the provider and preserve the original destination when the user returns to the application."},
                {"label": "API key automation fallback", "description": "Use a token for automated clients and support scripts, including 界 and e\u{301} in account names."},
                {"label": "Anonymous", "description": "Skip authentication entirely."}
            ],
            "multiSelect": false
        }]))]),
    });
    ctx.assert_snapshot();
    ctx.pass_dialog_key_guard();
    ctx.press_key(
        crossterm::event::KeyCode::Down,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.assert_snapshot_named("selected");
    ctx.set_viewport(32, 18);
    ctx.assert_snapshot_named("narrow");
});

app_story!(ask_user_question_multiple_questions, |ctx| {
    ctx.set_viewport(80, 22);
    ctx.engine(EngineEvent::ToolDispatch {
        invocation_id: protocol::InvocationId::new(1),
        request_id: 1,
        call_id: "aq-multi".into(),
        tool_name: "ask_user_question".into(),
        args: args([(
            "questions",
            json!([
                {
                    "header": "Auth method",
                    "question": "Which authentication method should I use?",
                    "options": [
                        { "label": "OAuth",   "description": "redirect to provider login" },
                        { "label": "API key", "description": "paste a secret token" },
                    ],
                    "multiSelect": false,
                },
                {
                    "header": "Storage",
                    "question": "Where should sessions live?",
                    "options": [
                        { "label": "Cookies",  "description": "signed, http-only" },
                        { "label": "Database", "description": "server-side rows" },
                    ],
                    "multiSelect": false,
                },
            ]),
        )]),
    });
    ctx.pass_dialog_key_guard();
    ctx.press_key(
        crossterm::event::KeyCode::Char('1'),
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.assert_snapshot();
    ctx.press_key(
        crossterm::event::KeyCode::Right,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.assert_snapshot_named("submit");
});

app_story!(ask_user_question_dialog_expanded_max_height, |ctx| {
    ctx.set_viewport(80, 22);
    open_ask_user_question_dialog(ctx);
    ctx.expand_active_dialog_to_max_height();
    ctx.assert_snapshot();
});

app_story!(ask_user_question_custom_input_wraps, |ctx| {
    ctx.set_viewport(52, 18);
    open_ask_user_question_dialog(ctx);
    ctx.pass_dialog_key_guard();
    ctx.press_tab();
    ctx.type_prompt(
        "Use OAuth for browser sign-in, but keep an API-key fallback for automation and support scripts.",
    );
    ctx.assert_snapshot();
});

app_story!(file_finder_dialog, |ctx| {
    ctx.set_viewport(120, 30);
    ctx.write_workspace_file(
        "src/main.rs",
        "fn main() {\n    println!(\"hello, smelt\");\n}\n",
    );
    ctx.write_workspace_file(
        "src/config.rs",
        "pub struct Config {\n    pub editor: String,\n}\n",
    );
    ctx.write_workspace_file("README.md", "# smelt\n");
    ctx.run_lua(
        r#"
        smelt.settings.file_icons = true
        smelt.settings.file_icon_colors = true
        smelt.files.search = function(query)
            local all = {
                { label = "src/main.rs", path = "src/main.rs" },
                { label = "src/config.rs", path = "src/config.rs" },
                { label = "README.md", path = "README.md" },
            }
            local items = {}
            for _, i in ipairs(smelt.fuzzy.rank(all, query)) do items[#items + 1] = all[i] end
            return { items = items, total_matched = #items, total_files = #all }
        end
        "#,
    );
    ctx.run_command("files");
    ctx.advance_time(100);
    ctx.wait_for_document("smelt.files.preview");
    ctx.assert_snapshot();
    ctx.type_prompt("config");
    ctx.advance_time(100);
    ctx.wait_for_document("smelt.files.preview");
    ctx.assert_snapshot();
});

app_story!(search_dialog, |ctx| {
    ctx.set_viewport(120, 30);
    ctx.write_workspace_file(
        "src/main.rs",
        "fn main() {\n    let task = spawn_task();\n    run(task);\n}\n",
    );
    ctx.write_workspace_file("notes.txt", "no match here\nTask list\n");
    ctx.run_command("search");
    ctx.type_prompt("task");
    // The count shows the searched share until the search finishes.
    ctx.wait_for_frame("finished search", |frame| {
        frame.contains("3 matches") && !frame.contains("3 matches ·")
    });
    ctx.wait_for_document("smelt.search.preview");
    ctx.assert_snapshot();
});

fn workspace_directories(ctx: &mut AppStoryCtx) {
    ctx.set_viewport(80, 16);
    ctx.write_workspace_file("../backend/main.rs", "fn main() {}\n");
    ctx.write_workspace_file("../docs/guide.md", "# Guide\n");
    ctx.write_workspace_file("../output/build.log", "");
    ctx.run_lua(
        r#"
        assert(smelt.workspace.attach('../backend'))
        assert(smelt.permissions.grant_directory('../docs', 'read'))
        assert(smelt.permissions.grant_directory('../output', 'write'))
        "#,
    );
}

app_story!(workspace, |ctx| {
    workspace_directories(ctx);
    ctx.run_command("workspace");
    ctx.assert_snapshot();
});

app_story!(workspace_access, |ctx| {
    workspace_directories(ctx);
    ctx.run_command("access");
    ctx.assert_snapshot();
});

app_story!(workspace_add_project, |ctx| {
    workspace_directories(ctx);
    for name in ["frontend", "website"] {
        ctx.write_workspace_file(&format!("../code/{name}/.git/HEAD"), "");
    }
    ctx.run_command("workspace add");
    ctx.wait_for_frame("checkouts", |frame| frame.contains("~/code/website/"));
    ctx.assert_snapshot();
});

fn workspace_repositories(ctx: &mut AppStoryCtx) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for name in ["frontend", "backend"] {
        let root = dir.path().join(name);
        assert!(std::process::Command::new("git")
            .args(["init", "-qb", "main"])
            .arg(&root)
            .status()
            .unwrap()
            .success());
        std::fs::write(
            root.join("main.rs"),
            format!("fn main() {{\n    start_{name}();\n}}\n"),
        )
        .unwrap();
    }
    ctx.relaunch_in(&dir.path().join("frontend"));
    ctx.set_viewport(120, 24);
    ctx.run_lua("assert(smelt.workspace.attach('../backend'))");
    dir
}

app_story!(workspace_file_completion, |ctx| {
    let _dir = workspace_repositories(ctx);
    ctx.set_viewport(60, 10);
    // Refreshes preserve the first result to arrive. Finish the query with
    // both projects indexed so the best match is selected deterministically.
    ctx.type_prompt("@mai");
    ctx.wait_for_frame("both project completions", |frame| {
        frame.contains("frontend/main.rs") && frame.contains("backend/main.rs")
    });
    ctx.type_prompt("n");
    ctx.assert_snapshot();
});

app_story!(workspace_files, |ctx| {
    use crossterm::event::{KeyCode, KeyModifiers};

    let _dir = workspace_repositories(ctx);
    ctx.run_command("files");
    ctx.wait_for_text("2 files");
    ctx.press_key(KeyCode::Up, KeyModifiers::NONE);
    ctx.wait_for_text("start_backend");
    ctx.wait_for_document("smelt.files.preview");
    ctx.assert_snapshot();
});

app_story!(workspace_search, |ctx| {
    let _dir = workspace_repositories(ctx);
    ctx.run_command("search");
    ctx.type_prompt("start_");
    ctx.wait_for_frame("finished workspace search", |frame| {
        frame.contains("2 matches") && !frame.contains("2 matches ·")
    });
    ctx.wait_for_document("smelt.search.preview");
    ctx.assert_snapshot();
});

app_story!(workspace_diff, |ctx| {
    use crossterm::event::{KeyCode, KeyModifiers};

    let _dir = workspace_repositories(ctx);
    ctx.run_command("diff");
    ctx.wait_for_text("start_frontend");
    ctx.wait_for_document("smelt.diff.status.preview");
    ctx.assert_snapshot_named("frontend");
    ctx.press_key(KeyCode::Char('j'), KeyModifiers::ALT);
    ctx.wait_for_text("start_backend");
    ctx.press_char('s');
    ctx.wait_for_text("everything is staged");
    ctx.assert_snapshot_named("backend_staged");
});

app_story!(resume_dialog, |ctx| {
    ctx.set_viewport(120, 18);
    // /resume drives `smelt.session.list()`. Seed real `SessionMeta`
    // fixtures through the app-owned session storage so the production
    // list path returns them, then run the real command. Going
    // through the typed struct (rather than hand-rolled JSON) means
    // a `SessionMeta` field rename breaks compilation, not silently
    // the snapshot.
    //
    // `time_ago` reads `smelt.time.now_ms()` at dialog-open; patch it to
    // a fixed epoch so the rendered "5m / 2h / 3d" column is byte-stable.
    let now_ms: u64 = 1_700_000_000_000;
    ctx.run_lua(&format!(
        "smelt.time.now_ms = function() return {now_ms} end"
    ));

    let cwd = ctx.app_cwd().to_string();
    // A live worktree of this project, one that is gone, and another
    // project that only all-projects shows.
    let worktree = format!("{cwd}/.worktrees/parser-fix");
    std::fs::create_dir_all(&worktree).unwrap();
    let gitdir = format!("{cwd}/.git/worktrees/parser-fix");
    std::fs::create_dir_all(&gitdir).unwrap();
    std::fs::write(format!("{worktree}/.git"), format!("gitdir: {gitdir}\n")).unwrap();
    let gone = format!("{cwd}/.worktrees/old-spike");
    let elsewhere = "/srv/elsewhere/api".to_string();
    let root_old = "1111111111111111111111111111111111111111111111111111111111111111";
    let root_forked = "2222222222222222222222222222222222222222222222222222222222222222";
    let fork_a = "3333333333333333333333333333333333333333333333333333333333333333";
    let fork_b = "4444444444444444444444444444444444444444444444444444444444444444";
    let nested = "5555555555555555555555555555555555555555555555555555555555555555";
    let other = "6666666666666666666666666666666666666666666666666666666666666666";
    let entries = [
        (
            root_old,
            "spike: notebook preview",
            now_ms - 5 * 86400 * 1000,
            1_500_000,
            None::<&str>,
            &gone,
        ),
        (
            root_forked,
            "first pass at the resume picker",
            now_ms - 26 * 3600 * 1000,
            87_654,
            None,
            &cwd,
        ),
        (
            fork_a,
            "fix prompt keybindings",
            now_ms - 7 * 3600 * 1000,
            1_037_000,
            Some(root_forked),
            &cwd,
        ),
        (
            other,
            "draft the api changelog",
            now_ms - 3 * 3600 * 1000,
            2_048,
            None,
            &elsewhere,
        ),
        (
            fork_b,
            "wire up the diff renderer",
            now_ms - 2 * 3600 * 1000,
            4_096,
            Some(root_forked),
            &cwd,
        ),
        (
            nested,
            "investigate parser regression",
            now_ms - 5 * 60 * 1000,
            12_345u64,
            Some(fork_b),
            &worktree,
        ),
    ];
    for (id, title, ts, bytes, parent_id, dir) in entries {
        let meta = smelt_session::SessionMeta {
            id: id.to_string(),
            title: Some(title.to_string()),
            slug: None,
            first_user_message: Some(title.into()),
            created_at_ms: ts,
            updated_at_ms: ts,
            mode: None,
            reasoning_effort: None,
            model: None,
            fast_mode: None,
            cwd: Some(dir.clone()),
            parent_id: parent_id.map(str::to_string),
            authoritative_context_tokens: None,
            display_context_tokens: None,
            history_len: None,
            checkpoint: None,
            checkpoint_events: Default::default(),
            text_bytes: Some(bytes),
        };
        ctx.write_session_meta(&meta);
    }
    ctx.run_command("resume");
    ctx.settle_tasks();
    ctx.assert_snapshot();

    let ctrl_w = |ctx: &mut AppStoryCtx| {
        ctx.press_key(
            crossterm::event::KeyCode::Char('w'),
            crossterm::event::KeyModifiers::CONTROL,
        )
    };
    ctx.press_key(
        crossterm::event::KeyCode::Up,
        crossterm::event::KeyModifiers::NONE,
    );
    ctrl_w(ctx);
    ctx.settle_tasks();
    ctx.assert_snapshot_named("all_projects");
    ctrl_w(ctx);

    ctx.type_prompt("parser");
    ctx.settle_tasks();
    ctx.assert_snapshot();

    ctx.set_viewport(40, 18);
    ctx.wait_for_text("investigate parser regression");
    ctx.assert_snapshot_named("narrow");
    ctrl_w(ctx);
    ctx.settle_tasks();
    assert!(ctx
        .frame_text()
        .lines()
        .next()
        .unwrap()
        .contains("cwd ⎇ parser-fix"));
});

app_story!(resume_delete_confirms, |ctx| {
    ctx.set_viewport(72, 18);
    let cwd = ctx.app_cwd().to_string();
    for (id, title, ts) in [
        ("a".repeat(64), "keep this session", 1_000),
        ("b".repeat(64), "drop this session", 2_000),
    ] {
        ctx.write_session_meta(&smelt_session::SessionMeta {
            id,
            title: Some(title.to_string()),
            slug: None,
            first_user_message: Some(title.into()),
            created_at_ms: ts,
            updated_at_ms: ts,
            mode: None,
            reasoning_effort: None,
            model: None,
            fast_mode: None,
            cwd: Some(cwd.clone()),
            parent_id: None,
            authoritative_context_tokens: None,
            display_context_tokens: None,
            history_len: None,
            checkpoint: None,
            checkpoint_events: Default::default(),
            text_bytes: Some(100),
        });
    }
    ctx.run_lua(
        r#"
        deleted = nil
        smelt.session.delete = function(id) deleted = id; return true end
    "#,
    );
    ctx.run_command("resume");
    ctx.settle_tasks();
    let frame = ctx.frame_text();
    assert!(frame.contains("ctrl+x delete"), "{frame}");

    let ctrl_x = |ctx: &mut AppStoryCtx| {
        ctx.press_key(
            crossterm::event::KeyCode::Char('x'),
            crossterm::event::KeyModifiers::CONTROL,
        )
    };
    ctrl_x(ctx);
    let frame = ctx.frame_text();
    assert!(frame.contains("delete drop this session?"), "{frame}");
    assert!(frame.contains("ctrl+x delete  esc keep"), "{frame}");
    ctx.assert_snapshot();
    ctx.press_key(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    );
    ctx.run_lua("assert(deleted == nil, tostring(deleted))");
    let frame = ctx.frame_text();
    assert!(frame.contains("drop this session"), "{frame}");

    ctrl_x(ctx);
    ctrl_x(ctx);
    ctx.settle_tasks();
    ctx.run_lua(&format!(
        "assert(deleted == '{}', tostring(deleted))",
        "b".repeat(64)
    ));
    assert!(!ctx.frame_text().contains("drop this session"));
    ctx.type_prompt("keep");
    ctx.settle_tasks();
    assert!(ctx.frame_text().contains("keep this session"));
});
