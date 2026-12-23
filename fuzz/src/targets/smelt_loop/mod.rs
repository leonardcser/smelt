//! TUI event loop target. A [`Scenario`] holds the initial app configuration
//! and a stream of terminal and engine operations; [`run`] drives a fresh
//! `TestApp` through it and enforces every state, resource, and registry
//! invariant. The JSON form of a scenario is the exact shape `arbitrary`
//! decodes from libFuzzer bytes, so crash artifacts convert losslessly.

mod op;
mod oracle;
mod plan;
mod scenario;
pub use op::*;
use oracle::*;
pub use plan::apply;
pub use scenario::*;

use crate::app::app_builder;
use crate::arb::short_string;
use crate::swarm::SwarmWeights;
use arbitrary::{Arbitrary, Unstructured};
use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use protocol::UiCommand;
use protocol::{
    AgentMode, Content, EngineEvent, HistoryDelta, Message, ModelError, ModelErrorKind,
    ReasoningBlock, ReasoningKind, TokenUsage, ToolOutcome,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use tui::app::test_harness::{Action, AllocBudget, SourceEvent, TestApp};
use tui::smelt_edit::VimMode;

pub type Input = Scenario;

pub const SPECIALS: &[KeyCode] = &[
    KeyCode::Enter,
    KeyCode::Esc,
    KeyCode::Backspace,
    KeyCode::Tab,
    KeyCode::Up,
    KeyCode::Down,
    KeyCode::Left,
    KeyCode::Right,
    KeyCode::Home,
    KeyCode::End,
    KeyCode::PageUp,
    KeyCode::PageDown,
    KeyCode::Delete,
];

pub const MAX_OPS: usize = 256;

/// Growth allowed in the process-global theme and namespace interners over
/// one scenario. They are append-only and shared by every input of a
/// process, so growth depends on what earlier inputs interned. The bound
/// still fails reproducibly: a fresh process interns at least as many new
/// names, so an input over it in a fuzzing process fails on replay too. It
/// catches names interned per operation, which grow with the input, while
/// the fixed names a scenario can intern stay far below it.
pub const INTERN_SLACK: usize = 64;

const RESIZE_MIN: u16 = 1;
const RESIZE_MAX: u16 = 400;

fn key_event(code: KeyCode, mods: KeyModifiers) -> TermEvent {
    TermEvent::Key(KeyEvent {
        code,
        modifiers: mods,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

fn clamp_dim(d: u16) -> u16 {
    d.clamp(RESIZE_MIN, RESIZE_MAX)
}

/// Compress the random `u8` call-id space down to `CALL_ID_BUCKETS` so
/// `ToolStarted` and `ToolFinished` actually pair up under random fuzz
/// inputs. Without this, collisions happen at 1/256 per pair, which the
/// coverage report shows is too rare to ever exercise the matching
/// branches in `handle_engine_event`.
const CALL_ID_BUCKETS: u8 = 8;

fn fuzz_invocation_id(id: u8) -> protocol::InvocationId {
    protocol::InvocationId::new(u64::from(id % CALL_ID_BUCKETS))
}

fn call_id_string(id: u8) -> String {
    format!("call-{:02x}", id % CALL_ID_BUCKETS)
}

/// Synthesize a deterministic, lightweight history vector for compaction
/// payloads. Rotates through user, terminal assistant, and tool-call assistant
/// turns so history updates and screen restoration exercise every variant.
fn synth_history(count: usize) -> Vec<protocol::HistoryItem> {
    (0..count)
        .map(|i| {
            let body = format!("compacted-{i}");
            let reasoning_blocks = if i % 4 == 0 {
                Vec::new()
            } else {
                vec![ReasoningBlock {
                    provider: "fuzz".to_string(),
                    data: serde_json::Value::Null,
                }]
            };
            match i % 3 {
                0 => protocol::HistoryItem::user(Content::text(body)),
                1 => protocol::HistoryItem::Assistant(protocol::AssistantStep::terminal(
                    Some(Content::text(body)),
                    None,
                    reasoning_blocks,
                )),
                _ => {
                    let invocation = protocol::ToolInvocation {
                        call_id: format!("synth-call-{i:02}"),
                        name: "synth".to_string(),
                        arguments: "{}".to_string(),
                        result: ToolOutcome::new(format!("synth-result-{i}"), false, None),
                        elapsed_ms: None,
                        called_at_ms: Some(i as u64),
                        provider: None,
                    };
                    protocol::HistoryItem::Assistant(protocol::AssistantStep::with_invocations(
                        Some(Content::text(body)),
                        None,
                        reasoning_blocks,
                        vec![invocation],
                    ))
                }
            }
        })
        .collect()
}

/// Should [`run`] render a frame after applying this op? `true`
/// covers anything that changes what would be on screen: input edits,
/// engine stream updates, resize, mouse drag, overlay/dialog motion,
/// reload (re-fires `ready`, may open splashes). `false` for ops
/// that only nudge clock or queue-meta state (`Tick`, `EngineReady`,
/// `EngineTokenUsage`) - rendering after those is pure cost. Lifting
/// every `content/*` parser out of 0% coverage is exactly what this
/// classification unlocks; the trade-off is one frame projection per
/// non-trivial op (≈50% of ops, on average).
fn render_trigger(op: &FuzzOp) -> bool {
    !matches!(
        op,
        FuzzOp::Tick(_) | FuzzOp::EngineReady | FuzzOp::EngineTokenUsage { .. }
    )
}

/// Build a fresh `TestApp` configured for the scenario's initial state.
/// Bypasses the invariant-only path so visual replay code can advance
/// step-by-step.
pub fn build_app(scenario: &Scenario) -> TestApp {
    app_builder()
        .with_vim(scenario.vim)
        .with_mode(scenario.mode.into())
        // The sandbox is empty. Report that synchronously so indexing can't
        // race the first prompt completion.
        .with_init_source(
            r#"
            smelt.files.search = function()
              return { items = {}, total_matched = 0, total_files = 0, total_dirs = 0, scanned = 0,
                ready = true, scanning = false, searching = false, status = "empty", message = "no matches" }
            end
            "#,
        )
        .build()
}

/// Apply the first `n` ops from `scenario` to `app`. Used by replay
/// drivers that need to rewind to an earlier step by rebuilding and
/// fast-forwarding.
pub fn apply_n(app: &mut TestApp, scenario: &Scenario, n: usize) {
    let n = n.min(scenario.ops.len()).min(MAX_OPS);
    for op in scenario.ops.iter().take(n).cloned() {
        apply(app, op);
        if app.quit_requested() {
            break;
        }
    }
}

/// The state after each step, without the app's private directory.
#[cfg(test)]
pub(crate) fn trace(input: Input) -> Vec<String> {
    let mut steps = Vec::new();
    run_observed(input, |_, app| {
        let state = format!("{:?}", Snapshot::capture(app));
        steps.push(state.replace(app.cwd_str(), "<cwd>"));
    });
    steps
}

/// Drive a fresh `TestApp` through a scenario from start to finish.
/// Returns when the scenario is exhausted or the app requests quit.
pub fn run(scenario: Scenario) {
    run_observed(scenario, |_, _| {});
}

/// Replay with the same runtime isolation, render scheduling, and invariants as
/// fuzzing. `Some(index)` follows the operation and its scheduled render;
/// `None` follows the final render, even for an empty scenario.
pub fn run_observed(scenario: Scenario, mut observe: impl FnMut(Option<usize>, &TestApp)) {
    crate::runtime::with_app_runtime("smelt_loop", || {
        let mut app = build_app(&scenario);
        let theme_baseline = smelt_style::theme::registry_len();
        let ns_baseline = smelt_buffer::buffer::namespace_count();

        let take = scenario.ops.len().min(MAX_OPS);
        for (index, op) in scenario.ops.into_iter().take(take).enumerate() {
            let render_after = render_trigger(&op);
            apply(&mut app, op);
            if !app.quit_requested() {
                app.settle_ready_workspace();
                if render_after {
                    app.render_silent();
                }
            }
            observe(Some(index), &app);
            if app.quit_requested() {
                break;
            }
        }
        // Always render once at the end so the final state passes through the
        // projection - covers scenarios that end on a `Tick` and would
        // otherwise skip the renderer entirely.
        app.render_silent();
        observe(None, &app);

        let theme_end = smelt_style::theme::registry_len();
        let ns_end = smelt_buffer::buffer::namespace_count();
        assert!(
            theme_end <= theme_baseline + INTERN_SLACK,
            "theme registry leaked: {} -> {} (slack {})",
            theme_baseline,
            theme_end,
            INTERN_SLACK
        );
        assert!(
            ns_end <= ns_baseline + INTERN_SLACK,
            "namespace registry leaked: {} -> {} (slack {})",
            ns_baseline,
            ns_end,
            INTERN_SLACK
        );
        app.assert_lua_runtime_released();
    });
}
