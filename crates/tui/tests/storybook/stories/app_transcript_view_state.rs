//! Transcript block view-state stories. Tool and tool-group states live in
//! their own story modules so block-level collapsed/peek/expanded behavior is
//! easy to inspect without duplicate tool coverage.

use protocol::TurnEvent;
use protocol::{EngineEvent, StyledLines};
use serde_json::json;
use smelt_core::{KeptHistoryItem, ToolStatus};

use crate::app_story;

const THINKING: &str = "**Inspecting the renderer**\nRead the transcript model first.\nCheck the Lua defaults next.\nCompare the rendered rows.\nUpdate the stories last.\nRun the snapshot tests.\nReview the final diff.";
const THINKING_UNTITLED: &str = "Read the transcript model first.\nCheck the Lua defaults next.\nCompare the rendered rows.\nUpdate the stories last.\nRun the snapshot tests.\nReview the final diff.";
const COMPACTED_SUMMARY: &str =
    "Compacted 8 earlier turns: parser refactor, renderer wiring, three bug fixes.";
const COMPACTION_PREVIEW_SUMMARY: &str = concat!(
    "# Goal\nSummarize earlier turns while preserving the active task.\n\n",
    "# Progress\n- Read the transcript model.\n- Added a streaming preview block.\n",
    "- Kept the final checkpoint marker separate.\n\n",
    "# Next steps\nUpdate stories and run focused tests."
);

app_story!(user_message_block_states, |ctx| {
    ctx.set_viewport(64, 14);
    ctx.push_user_turn("Plan the parser refactor.\nKeep the API stable.\nAdd regression tests.");
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold({ kind = 'user' }, 'close')");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(assistant_text_block_states, |ctx| {
    ctx.set_viewport(64, 14);
    ctx.engine(EngineEvent::Turn(TurnEvent::Text {
        content: "I'll inspect the parser, update the call sites, and then run the focused regression tests.".into(),
    }));
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold({ kind = 'assistant' }, 'close')");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(code_line_block_states, |ctx| {
    ctx.set_viewport(64, 10);
    ctx.push_code_line("fn parse(input: &str) -> Result<Ast>", "rust");
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold({ kind = 'code' }, 'close')");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(mode_block_states, |ctx| {
    ctx.set_viewport(64, 10);
    ctx.push_mode_block("Plan mode enabled", "◆ ", "SmeltAccent");
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold({ kind = 'mode' }, 'close')");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(process_delivery_block_states, |ctx| {
    ctx.set_viewport(64, 10);
    ctx.push_background_process_completed(
        "4210",
        Some(0),
        "Compiling project\n\x1b[32m12 tests passed\x1b[0m\nFinished successfully",
    );
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold({ kind = 'delivery' }, 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(native_agent_process_failed, |ctx| {
    ctx.set_viewport(64, 8);
    ctx.push_background_process_ended(
        "claude-code:b7x2k9",
        None,
        protocol::JobTermination::Failed,
        "error: address already in use",
    );
    ctx.run_lua("smelt.transcript.fold({ kind = 'delivery' }, 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(exec_block_states, |ctx| {
    ctx.set_viewport(64, 14);
    ctx.exec_with_output("ls -1 src", "lib.rs\nmain.rs\nparser.rs");
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold({ kind = 'exec' }, 'close')");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(thinking_block_states, |ctx| {
    ctx.set_viewport(56, 18);
    ctx.engine(EngineEvent::Turn(TurnEvent::Reasoning {
        kind: protocol::ReasoningKind::Raw,
        title: None,
        content: THINKING.into(),
    }));
    ctx.engine(EngineEvent::Turn(TurnEvent::Reasoning {
        kind: protocol::ReasoningKind::Raw,
        title: None,
        content: THINKING_UNTITLED.into(),
    }));

    ctx.run_lua("smelt.transcript.fold({ kind = 'thinking' }, 'close')");
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold({ kind = 'thinking' }, 'peek')");
    ctx.assert_snapshot_named("peek");

    ctx.run_lua("smelt.transcript.fold({ kind = 'thinking' }, 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(compacted_block_states, |ctx| {
    ctx.set_viewport(60, 9);
    ctx.push_compacted(COMPACTED_SUMMARY);
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold({ kind = 'compacted' }, 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(compacted_block_kept_states, |ctx| {
    // Expanded, the marker repeats what the model still sees verbatim after
    // the summary, rendered like the original transcript entries.
    ctx.set_viewport(60, 20);
    ctx.push_compacted_kept(
        COMPACTED_SUMMARY,
        vec![
            KeptHistoryItem::User {
                text: "fix the resume bug".into(),
            },
            KeptHistoryItem::Assistant {
                content: "Reading the session loader first.".into(),
            },
            KeptHistoryItem::Tool {
                name: "read_file".into(),
                summary: StyledLines::from_plain("crates/core/src/session.rs"),
                status: ToolStatus::Ok,
                presentation: Some(Box::new(
                    smelt_transcript::tool_presentation::ToolPresentation::from_result(
                        std::collections::HashMap::from([(
                            "file_path".into(),
                            json!("crates/core/src/session.rs"),
                        )]),
                        &protocol::ToolOutcome::new("first\nsecond\nthird".into(), false, None),
                    ),
                )),
            },
            KeptHistoryItem::Tool {
                name: "bash".into(),
                summary: StyledLines(vec![vec![protocol::StyledSpan {
                    text: "cargo test --lib".into(),
                    syntax: Some("bash".into()),
                    ..Default::default()
                }]]),
                status: ToolStatus::Ok,
                presentation: None,
            },
        ],
    );
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua("smelt.transcript.fold({ kind = 'compacted' }, 'open')");
    ctx.assert_snapshot_named("expanded");
});

app_story!(compaction_preview_block_states, |ctx| {
    ctx.set_viewport(60, 16);
    ctx.push_compaction_preview(COMPACTION_PREVIEW_SUMMARY);
    ctx.finish_stream_reveal();
    ctx.assert_snapshot_named("peek");

    ctx.run_lua("smelt.transcript.fold({ kind = 'compaction_preview' }, 'open')");
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold({ kind = 'compaction_preview' }, 'close')");
    ctx.assert_snapshot_named("collapsed");
});

app_story!(bash_multiline_header_indent, |ctx| {
    ctx.set_viewport(86, 18);
    ctx.tool_call(
        "bash",
        &[(
            "command",
            json!("set -euo pipefail\nrm -rf /tmp/smelt-fuzzy-check\nmkdir -p /tmp/smelt-fuzzy-check/src"),
        )],
        "done",
        Some(28_000),
    );
    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot();
});

app_story!(bash_long_command_header, |ctx| {
    ctx.set_viewport(86, 14);
    ctx.tool_call(
        "bash",
        &[
            (
                "command",
                json!("line one\nline two\nline three\nline four\nline five\nline six\nline seven"),
            ),
            ("description", json!("Print seven lines")),
        ],
        "done",
        Some(42_000),
    );
    ctx.assert_snapshot_named("peek");

    ctx.run_lua("smelt.transcript.fold('all', 'open')");
    ctx.assert_snapshot_named("expanded");

    ctx.run_lua("smelt.transcript.fold('all', 'close')");
    ctx.assert_snapshot_named("collapsed");

    ctx.run_lua(
        r#"
        smelt.settings.transcript = {
          limits = { tool_header_rows = 3 },
        }
        smelt.transcript.invalidate_renderer()
        smelt.transcript.fold('all', 'open')
        "#,
    );
    ctx.assert_snapshot_named("expanded_capped");
});

app_story!(transcript_settings_view_and_limits, |ctx| {
    ctx.set_viewport(86, 14);
    ctx.run_lua(
        r#"
        smelt.settings.transcript = {
          view = { tools = { bash = "collapsed" } },
          limits = { collapsed_error_rows = 2 },
        }
        smelt.transcript.invalidate_renderer()
        "#,
    );
    ctx.tool_call_error(
        "bash",
        &[("command", json!("cargo test --workspace"))],
        "error: test failed\nfailures:\n    app::tests::first\n    app::tests::second",
        Some(42),
    );
    ctx.assert_snapshot();
});

app_story!(transcript_presets, |ctx| {
    ctx.set_viewport(72, 48);
    ctx.push_user_turn("Fix the discount.");
    let think = |ctx: &mut crate::storybook::app_ctx::AppStoryCtx| {
        ctx.engine(EngineEvent::Turn(TurnEvent::Reasoning {
            kind: protocol::ReasoningKind::Raw,
            title: None,
            content: THINKING_UNTITLED.into(),
        }));
    };
    think(ctx);
    let source = "fn price() {}\nfn total() {}";
    ctx.tool_call("read_file", &[("file_path", json!("a.rs"))], source, None);
    think(ctx);
    ctx.tool_call("read_file", &[("file_path", json!("b.rs"))], source, None);
    ctx.tool_call(
        "write_file",
        &[
            ("file_path", json!("c.rs")),
            ("content", json!("fn clamp() {}\n")),
        ],
        "created c.rs",
        None,
    );
    ctx.tool_call(
        "bash",
        &[("command", json!("cargo test"))],
        "one\ntwo\nthree\nfour\nfive\nsix",
        None,
    );
    for (command, description) in [("cargo build", "Build the crate"), ("git status", "")] {
        ctx.tool_call(
            "bash",
            &[
                ("command", json!(command)),
                ("description", json!(description)),
            ],
            "done",
            None,
        );
    }
    ctx.tool_call_error(
        "bash",
        &[
            ("command", json!("cargo clippy")),
            ("description", json!("Lint the crate")),
        ],
        "error: unused variable",
        None,
    );
    ctx.push_user_turn("And the changes?");
    ctx.tool_call(
        "bash",
        &[
            ("command", json!("git diff --stat")),
            ("description", json!("Show the changed files")),
        ],
        "2 files changed",
        None,
    );
    ctx.assert_snapshot_named("default");

    ctx.run_lua("smelt.settings.transcript.preset = 'full'");
    ctx.assert_snapshot_named("full");

    ctx.run_lua("smelt.settings.transcript.preset = 'condensed'");
    ctx.assert_snapshot_named("condensed");

    ctx.run_lua("smelt.transcript.fold({ kind = 'thinking' }, 'open')");
    ctx.assert_snapshot_named("condensed_thinking_open");

    ctx.run_lua("smelt.transcript.fold('all', 'close')");
    ctx.assert_snapshot_named("condensed_closed_again");
});
