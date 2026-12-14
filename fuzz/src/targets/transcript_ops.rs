//! Focused sparse transcript interaction fuzzing. This target starts from a
//! resumed heterogeneous transcript and drives the user-interaction surfaces that
//! are hard to cover through generic app fuzzing: local wheel movement, cursor
//! commands, selection dragging, edge autoscroll, sparse search/reveal jumps,
//! scrollbar seeking, resize/reflow, tail-follow, appends, no-input renders,
//! mouse selection with multi-clicks and jitter, and Vim Visual selection and
//! yanks.
//!
//! Scroll ops are checked against the semantic scroll trace; selection ops
//! against the copy oracles of the harness: a selection keeps its text while
//! nothing moves it, a copy is what was highlighted, `gv` brings back what
//! the last Visual `y` copied, a multi-clicked unit survives jitter, and an
//! operator agrees with its Visual counterpart.
//!
//! One byte picks a swarm profile, so selection inputs do not drown the
//! scroll ones. Most inputs use a compact sparse fixture for throughput; a
//! small fraction use a larger sparse resume to keep deep virtualization
//! paths covered.

use crate::runtime::with_app_runtime;
use crate::swarm::SwarmWeights;
use arbitrary::{Arbitrary, Unstructured};
use serde::{Deserialize, Serialize};
use tui::app::test_harness::{TranscriptScrollProbeCommand, TranscriptScrollProbeEdge};

#[derive(Debug, Serialize, Deserialize)]
pub struct Input {
    records: u16,
    fixture: u8,
    width: u8,
    height: u8,
    ops: Vec<Op>,
    /// Optional postcondition on the last operation of a saved scenario.
    #[serde(skip_serializing_if = "Option::is_none")]
    expect: Option<Outcome>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Outcome {
    Agreement(String),
    Reselected,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Op {
    Wheel {
        down: bool,
        row: u8,
        ticks: u8,
    },
    WheelBurst {
        down: bool,
        row: u8,
        ticks: u8,
    },
    MixedWheelBurst {
        down: bool,
        row: u8,
        ticks: u8,
    },
    Click {
        row: u8,
        col: u8,
    },
    DragSelect {
        from_row: u8,
        to_row: u8,
        col: u8,
    },
    StartEdgeDrag {
        bottom: bool,
    },
    DragAutoscroll {
        ticks: u8,
    },
    FinishDrag,
    Command {
        kind: u8,
        repeat: u8,
    },
    Search {
        record: u16,
    },
    Reveal {
        record: u16,
    },
    Scrollbar {
        row: u8,
    },
    Resize {
        width: u8,
        height: u8,
    },
    Append {
        variant: u8,
    },
    FollowTail,
    NoInputRender,
    Render,
    SearchCommon,
    RepeatSearch {
        reverse: bool,
    },
    StartScrollbarDrag {
        row: u8,
    },
    DragScrollbar {
        row: u8,
    },
    FinishScrollbarDrag {
        row: u8,
    },
    UnsettledRender,
    /// Click `clicks - 1` times at a cell, then press there and hold.
    Press {
        row: i8,
        col: u8,
        clicks: u8,
    },
    /// Drag the held button to a cell, which may lie off the viewport.
    DragTo {
        row: i8,
        col: u8,
    },
    /// Move the held button a cell or two.
    Jitter {
        rows: i8,
        cols: i8,
    },
    Release,
    /// Vim tokens typed into the transcript, see the harness alphabet.
    VimKeys(Vec<u8>),
    /// `y` on the Visual selection.
    YankVisual,
    /// `gv` then `y`.
    ReselectYank,
    /// An operator and its Visual counterpart from the same cursor.
    Agreement {
        pair: u8,
        count: u8,
    },
    /// Append a block of markdown with quotes, code, links and wide text.
    AppendRich {
        variant: u8,
    },
}

/// Op kind names, in the order [`build_op`] builds them.
const OP_KINDS: &[&str] = &[
    "Wheel",
    "WheelBurst",
    "MixedWheelBurst",
    "Click",
    "DragSelect",
    "StartEdgeDrag",
    "DragAutoscroll",
    "FinishDrag",
    "Command",
    "Search",
    "Reveal",
    "Scrollbar",
    "Resize",
    "Append",
    "FollowTail",
    "NoInputRender",
    "Render",
    "SearchCommon",
    "RepeatSearch",
    "StartScrollbarDrag",
    "DragScrollbar",
    "FinishScrollbarDrag",
    "UnsettledRender",
    "Press",
    "DragTo",
    "Jitter",
    "Release",
    "VimKeys",
    "YankVisual",
    "ReselectYank",
    "Agreement",
    "AppendRich",
];

struct Profile {
    enabled: &'static [&'static str],
    boosted: &'static [&'static str],
}

const SCROLL_OPS: &[&str] = &[
    "Wheel",
    "WheelBurst",
    "MixedWheelBurst",
    "Click",
    "DragSelect",
    "StartEdgeDrag",
    "DragAutoscroll",
    "FinishDrag",
    "Command",
    "Search",
    "Reveal",
    "Scrollbar",
    "Resize",
    "Append",
    "FollowTail",
    "NoInputRender",
    "Render",
    "SearchCommon",
    "RepeatSearch",
    "StartScrollbarDrag",
    "DragScrollbar",
    "FinishScrollbarDrag",
    "UnsettledRender",
];

const PROFILES: &[Profile] = &[
    // Scrolling, as the target fuzzed before it took selection.
    Profile {
        enabled: SCROLL_OPS,
        boosted: &[],
    },
    // Mouse selection: presses, multi-clicks, drags and jitter while the
    // view scrolls and content arrives.
    Profile {
        enabled: &[
            "Press",
            "DragTo",
            "Jitter",
            "Release",
            "Wheel",
            "DragAutoscroll",
            "Append",
            "AppendRich",
            "Resize",
            "Render",
            "UnsettledRender",
        ],
        boosted: &["Press", "DragTo", "Jitter", "Release"],
    },
    // Vim Visual selection and yanks across scrolls, resizes and appends.
    Profile {
        enabled: &[
            "VimKeys",
            "YankVisual",
            "ReselectYank",
            "Agreement",
            "Resize",
            "Append",
            "AppendRich",
            "Wheel",
            "Command",
            "Search",
            "Reveal",
            "Scrollbar",
            "Render",
            "NoInputRender",
            "Click",
        ],
        boosted: &["VimKeys", "YankVisual", "ReselectYank", "Agreement"],
    },
];

/// One byte picks the uniform workload or one of [`PROFILES`].
fn swarm(u: &mut Unstructured<'_>) -> arbitrary::Result<SwarmWeights> {
    let pick = usize::from(u.arbitrary::<u8>()?) % (PROFILES.len() + 1);
    Ok(match pick.checked_sub(1).map(|index| &PROFILES[index]) {
        None => SwarmWeights::uniform(OP_KINDS.len()),
        Some(profile) => SwarmWeights::profile(OP_KINDS, profile.enabled, profile.boosted),
    })
}

fn build_op(kind: &str, u: &mut Unstructured<'_>) -> arbitrary::Result<Op> {
    Ok(match kind {
        "Wheel" => Op::Wheel {
            down: u.arbitrary()?,
            row: u.arbitrary()?,
            ticks: u.arbitrary()?,
        },
        "WheelBurst" => Op::WheelBurst {
            down: u.arbitrary()?,
            row: u.arbitrary()?,
            ticks: u.arbitrary()?,
        },
        "MixedWheelBurst" => Op::MixedWheelBurst {
            down: u.arbitrary()?,
            row: u.arbitrary()?,
            ticks: u.arbitrary()?,
        },
        "Click" => Op::Click {
            row: u.arbitrary()?,
            col: u.arbitrary()?,
        },
        "DragSelect" => Op::DragSelect {
            from_row: u.arbitrary()?,
            to_row: u.arbitrary()?,
            col: u.arbitrary()?,
        },
        "StartEdgeDrag" => Op::StartEdgeDrag {
            bottom: u.arbitrary()?,
        },
        "DragAutoscroll" => Op::DragAutoscroll {
            ticks: u.arbitrary()?,
        },
        "FinishDrag" => Op::FinishDrag,
        "Command" => Op::Command {
            kind: u.arbitrary()?,
            repeat: u.arbitrary()?,
        },
        "Search" => Op::Search {
            record: u.arbitrary()?,
        },
        "Reveal" => Op::Reveal {
            record: u.arbitrary()?,
        },
        "Scrollbar" => Op::Scrollbar {
            row: u.arbitrary()?,
        },
        "Resize" => Op::Resize {
            width: u.arbitrary()?,
            height: u.arbitrary()?,
        },
        "Append" => Op::Append {
            variant: u.arbitrary()?,
        },
        "FollowTail" => Op::FollowTail,
        "NoInputRender" => Op::NoInputRender,
        "Render" => Op::Render,
        "SearchCommon" => Op::SearchCommon,
        "RepeatSearch" => Op::RepeatSearch {
            reverse: u.arbitrary()?,
        },
        "StartScrollbarDrag" => Op::StartScrollbarDrag {
            row: u.arbitrary()?,
        },
        "DragScrollbar" => Op::DragScrollbar {
            row: u.arbitrary()?,
        },
        "FinishScrollbarDrag" => Op::FinishScrollbarDrag {
            row: u.arbitrary()?,
        },
        "UnsettledRender" => Op::UnsettledRender,
        "Press" => Op::Press {
            row: u.arbitrary()?,
            col: u.arbitrary()?,
            clicks: u.int_in_range(1..=3)?,
        },
        "DragTo" => Op::DragTo {
            row: u.arbitrary()?,
            col: u.arbitrary()?,
        },
        "Jitter" => Op::Jitter {
            rows: u.int_in_range(-2..=2)?,
            cols: u.int_in_range(-2..=2)?,
        },
        "Release" => Op::Release,
        "VimKeys" => {
            let len = u.int_in_range(1..=8)?;
            Op::VimKeys(
                (0..len)
                    .map(|_| u.arbitrary())
                    .collect::<arbitrary::Result<_>>()?,
            )
        }
        "YankVisual" => Op::YankVisual,
        "ReselectYank" => Op::ReselectYank,
        "Agreement" => Op::Agreement {
            pair: u.arbitrary()?,
            count: u.arbitrary()?,
        },
        "AppendRich" => Op::AppendRich {
            variant: u.arbitrary()?,
        },
        other => unreachable!("unknown op kind {other}"),
    })
}

const MAX_OPS: usize = 128;

impl<'a> Arbitrary<'a> for Input {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let records = u.arbitrary()?;
        let fixture = u.arbitrary()?;
        let width = u.arbitrary()?;
        let height = u.arbitrary()?;
        let swarm = swarm(u)?;
        let mut ops = Vec::new();
        while !u.is_empty() && ops.len() < MAX_OPS {
            ops.push(build_op(OP_KINDS[swarm.pick(u)?], u)?);
        }
        Ok(Self {
            records,
            fixture,
            width,
            height,
            ops,
            expect: None,
        })
    }
}

pub fn run(input: Input) {
    with_app_runtime("transcript_ops", || run_with_app(input));
}

fn run_with_app(input: Input) {
    let heavy_fixture = input.fixture.is_multiple_of(16);
    let record_count = if heavy_fixture {
        256 + usize::from(input.records % 512)
    } else {
        96 + usize::from(input.records % 96)
    };
    let op_limit = if heavy_fixture { 128 } else { 48 };
    let width = u16::from(input.width % 96).saturating_add(40);
    let height = u16::from(input.height % 28).saturating_add(10);
    let mut app = crate::app::app_builder().with_vim(true).build();
    app.install_sparse_transcript_scroll_fixture(record_count, width, height);

    let mut last = None;
    if input.expect.is_some() {
        assert!(
            input.ops.len() <= op_limit,
            "expected operation exceeds scenario limit"
        );
    }
    for op in input.ops.into_iter().take(op_limit) {
        last = run_op(&mut app, op);
        app.transcript_selection_check();
    }
    if let Some(expected) = input.expect {
        assert_eq!(last, Some(expected), "unexpected final transcript outcome");
    }
}

fn run_op(app: &mut tui::app::test_harness::TestApp, op: Op) -> Option<Outcome> {
    match op {
        Op::Wheel { down, row, ticks } => {
            for _ in 0..1 + ticks % 8 {
                app.transcript_scroll_probe_wheel(down, u16::from(row));
                app.transcript_scroll_probe_render();
            }
        }
        Op::WheelBurst { down, row, ticks } => {
            for _ in 0..1 + ticks % 2 {
                app.transcript_scroll_probe_wheel(down, u16::from(row));
            }
            app.transcript_scroll_probe_render();
        }
        Op::MixedWheelBurst {
            mut down,
            row,
            ticks,
        } => {
            for _ in 0..2 + ticks % 3 {
                app.transcript_scroll_probe_wheel(down, u16::from(row));
                down = !down;
            }
            app.transcript_scroll_probe_render();
        }
        Op::Click { row, col } => {
            app.transcript_selection_interrupt();
            app.transcript_scroll_probe_content_click(u16::from(row), u16::from(col));
            app.transcript_scroll_probe_render();
        }
        Op::DragSelect {
            from_row,
            to_row,
            col,
        } => {
            app.transcript_selection_interrupt();
            app.transcript_scroll_probe_drag_select(
                u16::from(from_row),
                u16::from(to_row),
                u16::from(col),
            );
            app.transcript_scroll_probe_render();
        }
        Op::StartEdgeDrag { bottom } => {
            app.transcript_selection_interrupt();
            let edge = if bottom {
                TranscriptScrollProbeEdge::Bottom
            } else {
                TranscriptScrollProbeEdge::Top
            };
            app.transcript_scroll_probe_start_edge_drag(edge);
            app.transcript_scroll_probe_render();
        }
        Op::DragAutoscroll { ticks } => {
            for _ in 0..1 + ticks % 16 {
                let _ = app.transcript_scroll_probe_drag_autoscroll_tick();
                app.transcript_scroll_probe_render();
            }
        }
        Op::FinishDrag => {
            app.transcript_selection_interrupt();
            app.transcript_scroll_probe_finish_drag();
            app.transcript_scroll_probe_render();
        }
        Op::Command { kind, repeat } => {
            let command = command(kind);
            for _ in 0..1 + repeat % 12 {
                app.transcript_scroll_probe_command(command);
                app.transcript_scroll_probe_render();
            }
        }
        Op::Search { record } => {
            app.transcript_scroll_probe_search_record(usize::from(record));
            app.transcript_scroll_probe_render();
        }
        Op::SearchCommon => {
            app.transcript_scroll_probe_search_common_text();
            app.transcript_scroll_probe_render();
        }
        Op::RepeatSearch { reverse } => {
            app.transcript_scroll_probe_repeat_search(reverse);
            app.transcript_scroll_probe_render();
        }
        Op::Reveal { record } => {
            app.transcript_scroll_probe_reveal_record(usize::from(record));
            app.transcript_scroll_probe_render();
        }
        Op::Scrollbar { row } => {
            app.transcript_scroll_probe_scrollbar_click(u16::from(row));
            app.transcript_scroll_probe_render();
        }
        Op::StartScrollbarDrag { row } => {
            app.transcript_scroll_probe_start_scrollbar_drag(u16::from(row));
            app.render_unsettled_silent();
        }
        Op::DragScrollbar { row } => {
            app.transcript_scroll_probe_drag_scrollbar(u16::from(row));
            app.render_unsettled_silent();
        }
        Op::FinishScrollbarDrag { row } => {
            app.transcript_scroll_probe_finish_scrollbar_drag(u16::from(row));
            app.render_unsettled_silent();
        }
        Op::UnsettledRender => {
            app.render_unsettled_silent();
        }
        Op::Resize { width, height } => {
            let width = u16::from(width % 96).saturating_add(32);
            let height = u16::from(height % 32).saturating_add(8);
            app.transcript_selection_neutral(true, |app| {
                app.transcript_scroll_probe_resize(width, height);
            });
        }
        Op::Append { variant } => {
            app.transcript_selection_neutral(false, |app| {
                app.transcript_scroll_probe_append(variant);
            });
        }
        Op::AppendRich { variant } => {
            app.transcript_selection_neutral(false, |app| {
                app.transcript_selection_append_rich(variant);
            });
        }
        Op::FollowTail => {
            app.transcript_scroll_probe_follow_tail();
            app.transcript_scroll_probe_render();
        }
        Op::NoInputRender => {
            app.transcript_selection_neutral(false, |app| {
                app.transcript_scroll_probe_no_input_render();
            });
        }
        Op::Render => app.transcript_selection_neutral(false, |_| {}),
        Op::Press { row, col, clicks } => {
            app.transcript_selection_press(i16::from(row), i16::from(col), clicks);
        }
        Op::DragTo { row, col } => {
            app.transcript_selection_drag_to(i16::from(row), i16::from(col));
        }
        Op::Jitter { rows, cols } => app.transcript_selection_jitter(rows, cols),
        Op::Release => app.transcript_selection_release(),
        Op::VimKeys(tokens) => app.transcript_selection_keys(&tokens),
        Op::YankVisual => app.transcript_selection_yank_visual(),
        Op::ReselectYank => {
            return app
                .transcript_selection_reselect_yank()
                .then_some(Outcome::Reselected)
        }
        Op::Agreement { pair, count } => {
            return app
                .transcript_selection_agreement(pair, count)
                .map(|operator| Outcome::Agreement(operator.to_owned()))
        }
    }
    None
}

fn command(kind: u8) -> TranscriptScrollProbeCommand {
    match kind % 8 {
        0 => TranscriptScrollProbeCommand::MoveDown,
        1 => TranscriptScrollProbeCommand::MoveUp,
        2 => TranscriptScrollProbeCommand::PageDown,
        3 => TranscriptScrollProbeCommand::PageUp,
        4 => TranscriptScrollProbeCommand::HalfPageDown,
        5 => TranscriptScrollProbeCommand::HalfPageUp,
        6 => TranscriptScrollProbeCommand::JumpTop,
        _ => TranscriptScrollProbeCommand::JumpBottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_kinds_name_every_op_in_build_order() {
        let mut bytes = [0u8; 64];
        for (index, kind) in OP_KINDS.iter().enumerate() {
            bytes.fill(index as u8);
            let op = build_op(kind, &mut Unstructured::new(&bytes)).expect("op builds");
            let name = serde_json::to_value(&op).expect("op serializes");
            let name = match name {
                serde_json::Value::String(name) => name,
                serde_json::Value::Object(map) => map.keys().next().cloned().unwrap_or_default(),
                other => panic!("unexpected op encoding {other}"),
            };
            assert_eq!(&name, kind);
        }
        for profile in PROFILES {
            SwarmWeights::profile(OP_KINDS, profile.enabled, profile.boosted);
        }
    }
}
