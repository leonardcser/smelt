//! Focused transcript/render shell target. It drives transcript-producing engine
//! events plus resize/scroll/render without prompt/Lua noise, so parser and
//! projection bugs get denser coverage than in the broad `smelt_loop` target.
//! Payloads are shaped like model output (markdown, ANSI, diffs, long lines) so
//! they reach the content renderers rather than only the plain-text path.

use crate::arb;
use crate::runtime::with_app_runtime;
use arbitrary::{Arbitrary, Unstructured};
use protocol::{Content, EngineEvent, HistoryDelta, HistoryItem, ReasoningKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use tui::app::test_harness::{SourceEvent, TestApp};

const MAX_OPS: usize = 96;
const MAX_LINES: usize = 8;

/// Invocation and call ids share this many buckets, so a tool's start, output
/// and finish pair up under random inputs instead of once in 256 draws.
const CALL_ID_BUCKETS: u8 = 8;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Op {
    StartTurn(u8),
    Text(Payload),
    TextDelta(Payload),
    Thinking(Payload),
    ThinkingDelta(Payload),
    ToolDraft {
        id: u8,
        name: ToolName,
        arg: Payload,
        splits: Vec<u8>,
        finish: bool,
    },
    ToolStart {
        id: u8,
        name: ToolName,
        arg: Payload,
    },
    ToolOutput {
        id: u8,
        text: Payload,
    },
    ToolFinish {
        id: u8,
        is_error: bool,
        text: Payload,
    },
    KnownToolRoundTrip {
        id: u8,
        kind: u8,
        is_error: bool,
        body: Payload,
    },
    Exec {
        command: String,
        output: Vec<Payload>,
        exit_code: Option<i8>,
    },
    ProcessEnded {
        id: u8,
        exit_code: Option<i8>,
    },
    Complete {
        count: u8,
    },
    Error(String),
    Resize {
        w: u8,
        h: u8,
    },
    Tick(u16),
    TranscriptGroups(u8),
    TranscriptProbe {
        kind: u8,
        row: u16,
        count: u8,
    },
}

/// Text shaped like model and tool output: markdown block and inline syntax,
/// ANSI escapes, unified-diff lines, long unbroken lines, raw bytes, and the
/// width and segmentation edge cases of [`arb::text`].
#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct Payload(String);

const MARKDOWN: &[&str] = &[
    "\n```rust\nfn main() {\n    let x = 1;\n}\n```\n",
    "\n```\n",
    "\n```diff\n-old\n+new\n```\n",
    "\n```mermaid\ngraph TD\n  A-->B\n```\n",
    "\n```json\n{\"a\": [1, 2]}\n",
    "\n# ",
    "\n## ",
    "\n### ",
    "\n- ",
    "\n  - ",
    "\n* ",
    "\n1. ",
    "\n2) ",
    "\n- [ ] ",
    "\n- [x] ",
    "\n> ",
    "\n> > ",
    "\n| a | b |\n| --- | :-: |\n| 1 | 2 |\n",
    "\n| x |\n|---|\n",
    "| ",
    "\n---\n",
    "\n    indented code\n",
    "`code`",
    "``",
    "**bold**",
    "*em*",
    "_em_",
    "~~gone~~",
    "[link](https://example.com/a_(b))",
    "<https://example.com>",
    "![image](a.png)",
    "[^1]",
    "\n[^1]: note\n",
    "<b>html</b>",
    "&amp;",
    "\\*",
    "$x^2$",
    "\n\n",
];

const ANSI: &[&str] = &[
    "\u{1b}[31m",
    "\u{1b}[1;4;7m",
    "\u{1b}[0m",
    "\u{1b}[m",
    "\u{1b}[38;5;208m",
    "\u{1b}[48;2;10;20;30m",
    "\u{1b}]8;;https://example.com\u{1b}\\",
    "\u{1b}]8;;\u{1b}\\",
    "\u{1b}[2K",
    "\u{1b}[1A",
    "\u{1b}[?25l",
    "\u{1b}(B",
    "\u{1b}[",
    "\r",
    "\u{8}",
];

const DIFF: &[&str] = &[
    "diff --git a/src/lib.rs b/src/lib.rs\n",
    "--- a/src/lib.rs\n+++ b/src/lib.rs\n",
    "@@ -1,3 +1,4 @@\n",
    "@@ -0,0 +1 @@\n",
    "+added line\n",
    "-removed line\n",
    " context line\n",
    "\\ No newline at end of file\n",
];

const WORDS: &[&str] = &["word ", "x", "中", "😀", "-", "/path/segment", "e\u{301}"];

impl<'a> Arbitrary<'a> for Payload {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut text = String::new();
        for _ in 0..u.int_in_range(0..=10)? {
            match u.int_in_range(0u8..=9)? {
                0..=2 => text.push_str(u.choose(MARKDOWN)?),
                3 => text.push_str(u.choose(ANSI)?),
                4 => text.push_str(u.choose(DIFF)?),
                5 => text.push_str(&u.choose(WORDS)?.repeat(u.int_in_range(16..=160)?)),
                6 => text.push_str(&arb::short_string(u, 48)?),
                _ => text.push_str(&arb::text(u, 6)?),
            }
        }
        Ok(Self(text))
    }
}

/// A tool name, usually one with a dedicated renderer.
#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
struct ToolName(String);

const TOOL_NAMES: &[&str] = &[
    "bash",
    "read_file",
    "edit_file",
    "write_file",
    "grep",
    "glob",
    "web_fetch",
    "web_search",
    "load_skill",
    "ask_user_question",
];

impl<'a> Arbitrary<'a> for ToolName {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self(if u.ratio(3u8, 4)? {
            (*u.choose(TOOL_NAMES)?).to_string()
        } else {
            arb::text(u, 4)?
        }))
    }
}

pub fn run(input: Input) {
    with_app_runtime("transcript_render", || run_with_app(input));
}

fn run_with_app(input: Input) {
    let mut app = crate::app::app_builder().build();

    for op in input.ops.into_iter().take(MAX_OPS) {
        apply(&mut app, op);
        app.render_silent();
        app.assert_invariants();
    }
}

fn apply(app: &mut TestApp, op: Op) {
    match op {
        Op::StartTurn(id) => app.start_turn(u64::from(id)),
        Op::Text(content) => feed(app, protocol::TurnEvent::Text { content: content.0 }),
        Op::TextDelta(delta) => feed(app, protocol::TurnEvent::TextDelta { delta: delta.0 }),
        Op::Thinking(content) => feed(
            app,
            protocol::TurnEvent::Reasoning {
                kind: ReasoningKind::Raw,
                title: None,
                content: content.0,
            },
        ),
        Op::ThinkingDelta(delta) => feed(
            app,
            protocol::TurnEvent::ReasoningPartDelta {
                id: "fuzz:raw:0".into(),
                kind: ReasoningKind::Raw,
                delta: delta.0,
                title: None,
            },
        ),
        Op::ToolDraft {
            id,
            name,
            arg,
            splits,
            finish,
        } => tool_draft(app, id, name.0, &arg.0, &splits, finish),
        Op::ToolStart { id, name, arg } => {
            let args = tool_args(&name.0, &arg.0);
            feed(
                app,
                protocol::TurnEvent::ToolStarted {
                    invocation_id: invocation_id(id),
                    call_id: call_id(id),
                    tool_name: name.0,
                    args,
                    called_at_ms: u64::from(id),
                },
            );
        }
        Op::ToolOutput { id, text } => feed(
            app,
            protocol::TurnEvent::ToolOutput {
                invocation_id: invocation_id(id),
                call_id: call_id(id),
                line: text.0,
            },
        ),
        Op::ToolFinish { id, is_error, text } => feed(
            app,
            protocol::TurnEvent::ToolFinished {
                tool_name: String::new(),
                invocation_id: invocation_id(id),
                call_id: call_id(id),
                result: protocol::ToolOutcome::new(text.0, is_error, None),
                elapsed_ms: None,
            },
        ),
        Op::KnownToolRoundTrip {
            id,
            kind,
            is_error,
            body,
        } => known_tool_round_trip(app, id, kind, is_error, &body.0),
        Op::Exec {
            command,
            output,
            exit_code,
        } => {
            app.start_exec(&command);
            for line in output.into_iter().take(MAX_LINES) {
                app.append_exec_output(line.0);
            }
            app.finish_exec(exit_code.map(i32::from));
        }
        Op::ProcessEnded { id, exit_code } => {
            let termination = if exit_code.is_some() {
                protocol::JobTermination::Exited
            } else {
                protocol::JobTermination::Signaled
            };
            app.handle_job_completed(
                format!("proc-{}", id % 4),
                exit_code.map(i32::from),
                termination,
            );
            // An idle completion submits a turn asynchronously.
            app.wait_for_turn_dispatch();
        }
        Op::Complete { count } => {
            // An idle completion is a cancelled turn's, whose history still
            // applies.
            let turn_id = app.current_turn_id().unwrap_or_else(|| app.next_turn_id());
            feed(
                app,
                protocol::TurnEvent::TurnComplete {
                    turn_id,
                    history: Some(HistoryDelta::new(0, history(count))),
                    meta: None,
                },
            );
        }
        Op::Error(message) => feed(
            app,
            protocol::TurnEvent::TurnError {
                message,
                kind: None,
                retry_at_ms: None,
            },
        ),
        Op::Resize { w, h } => app.feed_one(SourceEvent::Resize {
            width: u16::from(w % 120).max(1),
            height: u16::from(h % 40).max(1),
        }),
        Op::Tick(ms) => app.feed_one(SourceEvent::Tick(u64::from(ms))),
        Op::TranscriptGroups(kind) => register_transcript_group(app, kind),
        Op::TranscriptProbe { kind, row, count } => transcript_probe(app, kind, row, count),
    }
}

fn feed(app: &mut TestApp, event: protocol::TurnEvent) {
    app.feed_one(SourceEvent::engine(EngineEvent::Turn(event)));
}

/// Stream a tool call's JSON arguments in pieces cut at `splits`, as a
/// provider does while the model writes the call.
fn tool_draft(app: &mut TestApp, id: u8, name: String, arg: &str, splits: &[u8], finish: bool) {
    let stream_id = format!("stream-{}", id % CALL_ID_BUCKETS);
    let call_id = call_id(id);
    let arguments = Value::Object(tool_args(&name, arg).into_iter().collect()).to_string();
    feed(
        app,
        protocol::TurnEvent::ToolCallDraftStarted {
            stream_id: stream_id.clone(),
            call_id: Some(call_id.clone()),
            tool_name: Some(name.clone()),
            native: false,
        },
    );
    let mut cuts: Vec<usize> = splits
        .iter()
        .take(MAX_LINES)
        .map(|&split| usize::from(split) * arguments.len() / 256)
        .collect();
    cuts.sort_unstable();
    cuts.push(arguments.len());
    let mut start = 0;
    for end in cuts {
        feed(
            app,
            protocol::TurnEvent::ToolCallDraftDelta {
                stream_id: stream_id.clone(),
                call_id: Some(call_id.clone()),
                tool_name: Some(name.clone()),
                delta: smelt_text::slice(&arguments, start..end).to_string(),
            },
        );
        start = end;
    }
    if finish {
        feed(
            app,
            protocol::TurnEvent::ToolCallDraftFinished {
                stream_id,
                call_id,
                tool_name: name,
                arguments,
            },
        );
    }
}

/// Arguments for `name` that carry `arg` in the field its renderer shows.
fn tool_args(name: &str, arg: &str) -> HashMap<String, Value> {
    let fields: Vec<(&str, Value)> = match name {
        "bash" => vec![("command", json!(arg))],
        "read_file" => vec![("file_path", json!(arg)), ("offset", json!(3))],
        "edit_file" => vec![
            ("file_path", json!("/tmp/fuzz.rs")),
            ("old_string", json!(arg)),
            ("new_string", json!(reversed_lines(arg))),
        ],
        "write_file" => vec![
            ("file_path", json!("/tmp/fuzz.txt")),
            ("content", json!(arg)),
        ],
        "grep" | "glob" => vec![("pattern", json!(arg)), ("path", json!("src"))],
        "web_fetch" => vec![
            ("url", json!("https://example.com")),
            ("prompt", json!(arg)),
        ],
        "web_search" => vec![("query", json!(arg))],
        "load_skill" => vec![("name", json!(arg))],
        _ => vec![("value", json!(arg))],
    };
    fields
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

fn reversed_lines(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.reverse();
    lines.push("added line");
    lines.join("\n")
}

fn known_tool_round_trip(app: &mut TestApp, id: u8, kind: u8, is_error: bool, body: &str) {
    let invocation_id = invocation_id(id);
    let call_id = call_id(id);
    let (tool_name, args, content, metadata) = known_tool_payload(kind, body);
    if app.current_turn_id().is_none() {
        app.start_turn(u64::from(id));
    }
    feed(
        app,
        protocol::TurnEvent::ToolStarted {
            invocation_id,
            call_id: call_id.clone(),
            tool_name: tool_name.to_string(),
            args,
            called_at_ms: u64::from(id),
        },
    );
    for line in content.lines().take(MAX_LINES) {
        feed(
            app,
            protocol::TurnEvent::ToolOutput {
                invocation_id,
                call_id: call_id.clone(),
                line: line.to_string(),
            },
        );
    }
    feed(
        app,
        protocol::TurnEvent::ToolFinished {
            tool_name: tool_name.to_string(),
            invocation_id,
            call_id,
            result: protocol::ToolOutcome::new(content, is_error, metadata),
            elapsed_ms: Some(123),
        },
    );
}

/// A built-in tool call whose output and metadata embed `body`, in the shape
/// the real tool produces.
fn known_tool_payload(
    kind: u8,
    body: &str,
) -> (&'static str, HashMap<String, Value>, String, Option<Value>) {
    match kind % 6 {
        0 => (
            "bash",
            tool_args("bash", "printf 'one\\ntwo' && echo done"),
            format!("one\ntwo\n{body}\ndone\n"),
            None,
        ),
        1 => {
            let mut args = tool_args("grep", "needle");
            args.insert("output_mode".into(), json!("content"));
            let content: String = body
                .lines()
                .enumerate()
                .map(|(i, line)| format!("src/lib.rs:{}:{line}\n", i + 1))
                .collect();
            let count = content.lines().count();
            (
                "grep",
                args,
                content,
                Some(json!({ "display_count": { "value": count, "unit": "line" } })),
            )
        }
        2 => (
            "glob",
            tool_args("glob", "**/*.rs"),
            if body.is_empty() {
                "no matches found".into()
            } else {
                body.to_string()
            },
            Some(json!({ "display_count": { "value": body.lines().count(), "unit": "file" } })),
        ),
        3 => {
            let mut args = tool_args("read_file", "/tmp/fuzz.rs");
            args.insert("limit".into(), json!(body.lines().count().max(1)));
            let content = body
                .lines()
                .enumerate()
                .map(|(i, line)| format!("{:>4}\t{line}\n", i + 3))
                .collect();
            ("read_file", args, content, None)
        }
        4 => {
            let mut args = tool_args("edit_file", body);
            args.insert("replace_all".into(), json!(false));
            (
                "edit_file",
                args,
                "edited /tmp/fuzz.rs".into(),
                Some(json!({
                    "path": "/tmp/fuzz.rs",
                    "old_content": body,
                    "new_content": reversed_lines(body),
                })),
            )
        }
        _ => (
            "write_file",
            tool_args("write_file", body),
            "wrote /tmp/fuzz.txt".into(),
            None,
        ),
    }
}

fn register_transcript_group(app: &mut TestApp, kind: u8) {
    const SNIPPETS: &[&str] = &[
        r#"
          smelt.transcript.groups.register({
            name = "fuzz_tool_batch",
            selector = { kind = "tool" },
            bucket = { "name" },
            min = 2,
            default_view = "collapsed",
          })
          smelt.extend("transcript.root", "fuzz_tool_batch_renderer", function(next, node, ctx)
            if node.kind ~= "group" or node.name ~= "fuzz_tool_batch" then
              return next(node, ctx)
            end
            if node.view_state == "expanded" then
              return smelt.layout.group_children()
            end
            return smelt.layout.text("fuzz tools " .. tostring(node.child_count))
          end)
        "#,
        r#"
          smelt.transcript.groups.register({
            name = "fuzz_process_batch",
            selector = { kind = "delivery", fields = { event = "process_ended" } },
            bucket = { "process_id", "exit_code" },
            min = 2,
            default_view = "collapsed",
          })
          smelt.extend("transcript.root", "fuzz_process_batch_renderer", function(next, node, ctx)
            if node.kind == "group" and node.name == "fuzz_process_batch" then
              return smelt.layout.text("fuzz process " .. tostring(node.bucket) .. " x" .. tostring(node.child_count))
            end
            return next(node, ctx)
          end)
        "#,
        r#"
          smelt.extend("transcript.root", "fuzz_wrapper", function(next, block, ctx)
            local layout = next(block, ctx)
            if block.kind == "thinking" and ctx.view_state == "collapsed" then
              return smelt.layout.text("fuzz thinking")
            end
            return layout
          end)
        "#,
        r#"
          smelt.settings.transcript = {
            view = {
              blocks = { thinking = "collapsed" },
              tools = { read_file = "collapsed", grep = "collapsed", bash = "expanded" },
              groups = { fuzz_tool_batch = "expanded", fuzz_process_batch = "collapsed" },
            },
            limits = { tool_rows = 12, collapsed_error_rows = 3 },
          }
          smelt.transcript.invalidate_renderer()
        "#,
    ];
    let snippet = SNIPPETS[(kind as usize) % SNIPPETS.len()];
    app.run_lua_result(snippet)
        .unwrap_or_else(|error| panic!("transcript registration failed: {error}"));
}

fn transcript_probe(app: &mut TestApp, kind: u8, row: u16, count: u8) {
    let row = 1 + row % 256;
    let count = count % 32;
    let last = row + u16::from(count) - 1;
    let snippet = match kind % 10 {
        0 => format!(
            r#"
            local rows = smelt.transcript.rows({row}, {last})
            assert(type(rows) == "table", "rows() did not return a table")
            assert(#rows <= {count}, "rows() returned more rows than requested")
            for _, line in ipairs(rows) do
              assert(type(line) == "string", "rows() returned a non-string row")
            end
            "#
        ),
        1 => format!(
            "assert(type(smelt.transcript.fold({{ row = {row}, explicit = true }}, 'toggle')) == \"boolean\")"
        ),
        2 => "smelt.transcript.fold('all', 'close')".to_string(),
        3 => format!(
            "smelt.spawn(function() {} end)",
            block_snapshot_probe("loaded_blocks")
        ),
        4 => block_snapshot_probe("visible_blocks"),
        5 => "smelt.spawn(function() assert(type(smelt.transcript.loaded_text()) == \"string\") end)"
            .to_string(),
        6 => format!("assert(type(smelt.transcript.fold({{ row = {row} }}, 'toggle')) == \"boolean\")"),
        7 => "assert(type(smelt.transcript.fold({ kind = 'thinking' }, 'toggle')) == \"boolean\")"
            .to_string(),
        8 => "smelt.transcript.fold('all', 'open')".to_string(),
        _ => format!("smelt.transcript.win:reveal({row}, {{ top_padding = 1 }})"),
    };
    app.run_lua_result(&snippet)
        .unwrap_or_else(|error| panic!("transcript probe failed: {error}\n{snippet}"));
}

fn block_snapshot_probe(name: &str) -> String {
    format!(
        r#"
        local blocks = smelt.transcript.{name}()
        assert(type(blocks) == "table", "{name}() did not return a table")
        local prev_first_row = 1
        for _, block in ipairs(blocks) do
          assert(type(block) == "table", "{name}() returned a non-table block")
          assert(type(block.first_row) == "number", "block is missing first_row")
          assert(type(block.rows) == "number", "block is missing rows")
          assert(block.first_row >= prev_first_row, "blocks are not ordered by first_row")
          assert(block.rows >= 0, "block has negative rows")
          prev_first_row = block.first_row
        end
        "#
    )
}

fn invocation_id(id: u8) -> protocol::InvocationId {
    protocol::InvocationId::new(u64::from(id % CALL_ID_BUCKETS))
}

fn call_id(id: u8) -> String {
    format!("call-{}", id % CALL_ID_BUCKETS)
}

fn history(count: u8) -> Vec<HistoryItem> {
    (0..usize::from(count.min(8)))
        .map(|i| {
            if i % 2 == 0 {
                HistoryItem::user(Content::text(format!("user {i}")))
            } else {
                HistoryItem::Assistant(protocol::AssistantStep::terminal(
                    Some(Content::text(format!("assistant {i}"))),
                    None,
                    Vec::new(),
                ))
            }
        })
        .collect()
}
