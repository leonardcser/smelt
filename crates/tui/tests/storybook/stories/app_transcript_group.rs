//! Built-in transcript group rendering. These stories drive adjacent terminal
//! tool calls through the real app pipeline so virtual tool-group nodes are
//! planned by Rust and rendered through the bundled Lua root renderer.

use serde_json::json;

use crate::app_story;

app_story!(explore_tool_group_states, |ctx| {
    ctx.set_viewport(90, 24);
    ctx.run_config_lua("require('smelt.plugins.grep'); require('smelt.plugins.glob')");
    ctx.run_config_lua("require('smelt.plugins.lsp').setup({ servers = {} })");
    ctx.tool_call(
        "read_file",
        &[("file_path", json!("src/lib.rs"))],
        "pub mod api;\npub mod runtime;\n",
        Some(3),
    );
    ctx.tool_call_with_metadata(
        "grep",
        &[
            ("pattern", json!("render_group")),
            ("path", json!("crates/tui/src")),
            ("output_mode", json!("files_with_matches")),
        ],
        "crates/tui/src/content/display_layout.rs\ncrates/tui/src/content/transcript_scene.rs",
        json!({ "display_count": { "value": 2, "unit": "file" } }),
        Some(8),
    );
    ctx.tool_call_with_metadata(
        "glob",
        &[
            ("pattern", json!("**/*.rs")),
            ("path", json!("crates/tui/src")),
        ],
        "crates/tui/src/app.rs\ncrates/tui/src/commands.rs\ncrates/tui/src/theme.rs",
        json!({ "display_count": { "value": 3, "unit": "file" } }),
        Some(5),
    );
    ctx.tool_call_with_metadata(
        "outline",
        &[
            ("file_path", json!("crates/tui/src/app.rs")),
            ("kind", json!("function")),
            ("name_contains", json!("render")),
            ("max_depth", json!(2)),
        ],
        "2 symbols\n- fn render 40:1-72:2\n- fn render_prompt 74:1-91:2",
        json!({ "display_count": { "value": 2, "unit": "symbol" } }),
        Some(7),
    );
    ctx.tool_call_with_metadata(
        "find_symbol",
        &[
            ("query", json!("RenderNode")),
            ("kind", json!("enum")),
            ("path_glob", json!("crates/tui/**/*.rs")),
        ],
        "1 symbol\n- enum RenderNode - crates/tui/src/content/transcript_scene.rs:26:1",
        json!({ "display_count": { "value": 1, "unit": "symbol" } }),
        Some(4),
    );
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(lsp_tool_group_states, |ctx| {
    ctx.set_viewport(90, 24);
    ctx.run_config_lua("require('smelt.plugins.lsp').setup({ servers = {} })");
    ctx.tool_call(
        "inspect_symbol",
        &[
            ("query", json!("RenderNode")),
            ("kind", json!("enum")),
            ("path_glob", json!("crates/tui/**/*.rs")),
        ],
        "enclosing: enum RenderNode\ndefinitions: 1 location",
        Some(6),
    );
    ctx.tool_call(
        "inspect_symbol_at",
        &[
            (
                "file_path",
                json!("crates/tui/src/content/transcript_scene.rs"),
            ),
            ("line", json!(26)),
            ("column", json!(17)),
        ],
        "enclosing: enum RenderNode\nreferences: 12 references",
        Some(5),
    );
    ctx.tool_call(
        "find_definition",
        &[
            (
                "file_path",
                json!("crates/tui/src/content/transcript_scene.rs"),
            ),
            ("line", json!(44)),
            ("column", json!(19)),
        ],
        "1 definition\n- crates/core/src/transcript_model.rs:118:1",
        Some(4),
    );
    ctx.tool_call(
        "find_references",
        &[
            ("file_path", json!("crates/tui/src/content/transcript_scene.rs")),
            ("line", json!(26)),
            ("column", json!(17)),
        ],
        "2 references\n- crates/tui/src/content/transcript_scene.rs:44:13\n- crates/tui/src/content/transcript_buf.rs:812:9",
        Some(8),
    );
    ctx.tool_call(
        "diagnostics",
        &[(
            "file_path",
            json!("crates/tui/src/content/transcript_scene.rs"),
        )],
        "no diagnostics",
        Some(3),
    );
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(execute_tool_group_states, |ctx| {
    ctx.set_viewport(64, 24);
    ctx.tool_call(
        "bash",
        &[
            ("command", json!("git status --short")),
            ("description", json!("Check working tree status")),
        ],
        " M src/lib.rs",
        Some(40),
    );
    ctx.tool_call(
        "bash",
        &[
            (
                "command",
                json!("python3 - <<'EOF'\nimport os\nprint(len(os.listdir('.')))\nEOF"),
            ),
            ("description", json!("Count files")),
        ],
        "12",
        Some(90),
    );
    ctx.tool_call(
        "bash",
        &[
            (
                "command",
                json!("grep -rn \"TODO\" src tests docs --include=*.rs | sort | uniq -c"),
            ),
            (
                "description",
                json!("Count TODO markers across the source, tests and docs"),
            ),
        ],
        "3 src/lib.rs",
        Some(120),
    );
    ctx.tool_call_error(
        "bash",
        &[("command", json!("cat missing.txt"))],
        "cat: missing.txt: No such file or directory",
        Some(10),
    );
    ctx.tool_call(
        "stop_process",
        &[("id", json!("proc_1"))],
        "stopped proc_1",
        Some(5),
    );
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(execute_group_mixed_command_lengths, |ctx| {
    ctx.set_viewport(120, 16);
    ctx.tool_call_error(
        "bash",
        &[
            ("command", json!("cargo clippy --workspace")),
            ("description", json!("Lint every crate")),
        ],
        "error: unused variable",
        Some(40),
    );
    ctx.tool_call(
        "bash",
        &[
            ("command", json!("cargo fmt --all --check")),
            ("description", json!("Check formatting")),
        ],
        "",
        Some(40),
    );
    for (command, description) in [
        (
            "rg -n 'annotation_col' runtime crates docs --glob '!*.snap' | sort | uniq -c | tail -120",
            "Find every use of the shared column",
        ),
        ("git push origin main", "Push main"),
        (
            "cargo install --locked --path . --bin smelt --profile release-fast --force && smelt --version",
            "Install release build",
        ),
        (
            "git status --short --branch; rg -n 'check config|config check|--lua|--headless' docs src",
            "Check config overrides in the docs and sources, then every flag that can replace one",
        ),
    ] {
        ctx.tool_call(
            "bash",
            &[
                ("command", json!(command)),
                ("description", json!(description)),
            ],
            "done",
            Some(40),
        );
    }
    ctx.assert_snapshot_named("collapsed");

    ctx.set_viewport(100, 20);
    ctx.assert_snapshot_named("collapsed_narrow");
});

app_story!(custom_tool_header_sources, |ctx| {
    ctx.set_viewport(64, 20);
    for cmd in ["git status", "git diff"] {
        ctx.tool_call(
            "bash",
            &[
                ("command", json!(cmd)),
                ("description", json!("Inspect changes")),
            ],
            "done",
            Some(1500),
        );
    }
    assert!(ctx.frame_text().contains("# Inspect changes"));
    ctx.run_lua(
        r##"
        local h = smelt.transcript.header
        h:add("description", function()
            return { { text = "# " }, { text = "two styles", style = "SmeltAccent" } }
        end, { tool = "bash" })
        "##,
    );
    let frame = ctx.frame_text();
    let columns: Vec<_> = frame
        .lines()
        .filter_map(|line| line.find("# two styles"))
        .collect();
    assert_eq!(columns.len(), 2, "{frame}");
    assert_eq!(columns[0], columns[1], "{frame}");
    ctx.run_lua(
        r#"
        beside = function()
            local h = smelt.transcript.header
            h:add("description", h:builtin("description"), { tool = "bash", section = "annotation" })
        end
        beside()
        "#,
    );
    let beside = ctx.frame_text();
    assert!(
        beside.contains("  bash git diff  # Inspect changes"),
        "{beside}"
    );
    ctx.run_lua(
        r#"
        local h = smelt.transcript.header
        h:remove("timestamp")
        h:remove("duration")
        h:remove("description", { tool = "bash" })
        h:add("label", function(ctx) return ctx.preview and "run" or "$" end, { tool = "bash" })
        "#,
    );
    let grouped = ctx.frame_text();
    assert!(grouped.contains("* execute ×2"), "{grouped}");
    assert!(grouped.contains("run git diff"), "{grouped}");
    assert!(!grouped.contains('#') && !grouped.contains("14:37:"));
    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    let open = ctx.frame_text();
    assert!(open.contains("* $ git status"), "{open}");
    assert!(!open.contains('#') && !open.contains("1.5s") && !open.contains("14:37:"));
    ctx.run_lua("beside()");
    let beside = ctx.frame_text();
    assert!(
        beside.contains("* $ git status  # Inspect changes"),
        "{beside}"
    );
    ctx.run_lua(
        r#"
        local h = smelt.transcript.header
        h:clear()
        h:add("label", h:builtin("label"))
        h:add("tag", function() return "ok" end, { section = "right" })
        local reg = h:add("tag", function() return "temp" end)
        reg:remove()
        "#,
    );
    let custom = ctx.frame_text();
    assert!(
        custom
            .lines()
            .any(|line| line.starts_with("bash git diff") && line.ends_with("ok")),
        "{custom}"
    );
});

app_story!(web_tool_group_states, |ctx| {
    ctx.set_viewport(90, 24);
    ctx.tool_call(
        "web_search",
        &[("query", json!("rust unicode width crate"))],
        "1. unicode-width - crates.io\n2. unicode-segmentation - crates.io",
        Some(330),
    );
    ctx.tool_call(
        "web_fetch",
        &[
            (
                "url",
                json!("https://docs.rs/unicode-width/latest/unicode_width/"),
            ),
            ("prompt", json!("Find the latest release version")),
        ],
        "The latest release is 0.2.2.",
        Some(820),
    );
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(successful_background_process_group, |ctx| {
    ctx.set_viewport(76, 14);
    ctx.push_background_process_completed("4210", Some(0), "tests passed");
    ctx.push_background_process_completed("4211", Some(0), "build succeeded");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(monitor_event_pending, |ctx| {
    use protocol::{DeliveryEvent, EngineEvent, HistoryNote, JobTermination};
    ctx.set_viewport(76, 14);
    let monitor = |body| {
        HistoryNote::delivery(
            DeliveryEvent::MonitorEvent {
                process_id: "b1".into(),
                name: "watch log".into(),
            },
            body,
        )
    };
    ctx.engine(EngineEvent::NativeHeldNotes {
        notes: vec![
            monitor("first"),
            monitor("second"),
            HistoryNote::delivery(
                DeliveryEvent::process_ended("4210", Some(0), JobTermination::Exited),
                "",
            ),
            HistoryNote::delivery(
                DeliveryEvent::AgentMessage {
                    from: "worker".into(),
                },
                "Done.",
            ),
        ],
    });
    ctx.assert_snapshot_named("mixed");
    ctx.engine(EngineEvent::NativeHeldNotes {
        notes: vec![monitor("second")],
    });
    ctx.assert_snapshot_named("single");
});

app_story!(monitor_event_states, |ctx| {
    ctx.set_viewport(76, 14);
    ctx.monitor_event("watch log", "# build failed");
    ctx.assert_snapshot_named("single");
    ctx.monitor_event("watch log", "tests passed");
    ctx.assert_snapshot_named("collapsed");
    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(background_process_group_states, |ctx| {
    ctx.set_viewport(76, 14);
    ctx.push_background_process_completed("4210", Some(0), "tests passed");
    ctx.push_background_process_completed(
        "4211",
        Some(1),
        "error: compilation failed\nsee build.log",
    );
    ctx.push_background_process_completed("4212", None, "");
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");
});
