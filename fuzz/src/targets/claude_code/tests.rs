use super::*;
use crate::explore::SplitMix;
use arbitrary::Unstructured;

fn input(bytes: &[u8]) -> Input {
    Input::arbitrary(&mut Unstructured::new(bytes)).expect("decode simulation input")
}

const EAGER: Policy = Policy {
    native: Answer::Yes,
    smelt: Answer::Yes,
    permission: Answer::Yes,
    dispatch: Answer::Yes,
};

fn scripted(ops: Vec<Op>) -> Input {
    Input {
        setup: Setup {
            ephemeral: false,
            headless: false,
            no_tools: false,
        },
        policy: EAGER,
        ops,
    }
}

fn start() -> Op {
    Op::Start {
        kind: 0,
        words: 1,
        model: 0,
        effort: 0,
        fast: false,
    }
}

#[test]
fn a_turn_claude_code_answers_completes() {
    let _guard = crate::serial_test_guard();
    let events = trace(scripted(vec![
        start(),
        Op::Init { ok: true },
        Op::Take { pick: 0, how: 0 },
        Op::Assistant {
            text: Some(1),
            thinking: None,
            tools: Vec::new(),
            usage: true,
        },
        Op::Result { kind: 0 },
        Op::State { state: 0 },
    ]));
    assert!(
        events.iter().any(|line| line.contains("TurnComplete")),
        "{events:#?}"
    );
}

#[test]
fn move_results_leave_the_root_turn_open_for_the_latest_workspace() {
    let _guard = crate::serial_test_guard();
    run(scripted(vec![
        start(),
        Op::Init { ok: true },
        Op::Take { pick: 0, how: 0 },
        Op::Move { workspace: 1 },
        Op::Result { kind: 0 },
        Op::Move { workspace: 2 },
        Op::Result { kind: 0 },
    ]));
}

#[test]
fn steers_and_notes_join_once_taken() {
    let _guard = crate::serial_test_guard();
    run(scripted(vec![
        start(),
        Op::Init { ok: true },
        Op::Take { pick: 0, how: 0 },
        Op::Steer { words: 1 },
        Op::Note { words: 2 },
        Op::Steer { words: 3 },
        Op::Take { pick: 1, how: 1 },
        Op::Take { pick: 0, how: 1 },
        Op::Result { kind: 0 },
    ]));
}

#[test]
fn tool_calls_through_gates_settle() {
    let _guard = crate::serial_test_guard();
    let tools = (0..TOOLS.len() as u8)
        .map(|tool| ToolSpec {
            tool,
            arg: tool,
            reuse: false,
        })
        .collect::<Vec<_>>();
    let mut ops = vec![start(), Op::Init { ok: true }, Op::Take { pick: 0, how: 0 }];
    for chunk in tools.chunks(MAX_TOOLS_PER_MESSAGE) {
        ops.push(Op::Assistant {
            text: None,
            thinking: None,
            tools: chunk.to_vec(),
            usage: false,
        });
    }
    for pick in 0..TOOLS.len() as u8 {
        ops.push(Op::Hook { pick });
        ops.push(Op::CanUse { pick });
    }
    ops.push(Op::Mcp { kind: 3 });
    ops.push(Op::Edited { pick: 0 });
    run(scripted(ops));
}

#[test]
fn mutated_task_start_announces_one_background_agent_and_delivers_its_report() {
    let _guard = crate::serial_test_guard();
    let input = serde_json::from_str(include_str!(
        "../../../seeds/claude_code/mutated-task-start.json"
    ))
    .expect("read background agent scenario");
    simulate(input, false, |sim| {
        assert_eq!(sim.agent_generations.len(), 1);
        // check_history verifies exactly one delivery for each expected marker.
        assert_eq!(
            sim.expected
                .iter()
                .filter(|note| note.kind == NoteKind::BackgroundReport)
                .count(),
            1
        );
    });
}

#[test]
fn background_work_outlives_the_turn_and_reports() {
    let _guard = crate::serial_test_guard();
    run(scripted(vec![
        start(),
        Op::Init { ok: true },
        Op::Take { pick: 0, how: 0 },
        Op::Assistant {
            text: None,
            thinking: None,
            tools: vec![
                ToolSpec {
                    tool: 4,
                    arg: 0,
                    reuse: false,
                },
                ToolSpec {
                    tool: 0,
                    arg: 0,
                    reuse: false,
                },
            ],
            usage: false,
        },
        Op::TaskStart {
            agent: true,
            pick: 0,
            background: true,
            restart: false,
        },
        Op::TaskStart {
            agent: false,
            pick: 0,
            background: true,
            restart: false,
        },
        Op::ToolResult {
            pick: 0,
            outcome: 1,
        },
        Op::ToolResult {
            pick: 0,
            outcome: 1,
        },
        Op::Result { kind: 0 },
        Op::State { state: 0 },
        Op::Child { pick: 0, kind: 0 },
        Op::TaskNotify {
            pick: 0,
            status: 0,
            waiting: 0,
        },
        Op::Advance { centis: 200 },
    ]));
}

#[test]
fn generated_scenarios_replay_identically() {
    let _guard = crate::serial_test_guard();
    for seed in 0..60 {
        let bytes = SplitMix(seed).bytes(384);
        let first = trace(input(&bytes));
        let second = trace(input(&bytes));
        assert_eq!(first, second, "seed {seed} produced different traces");
    }
}

#[test]
fn generated_scenarios_satisfy_every_oracle() {
    let _guard = crate::serial_test_guard();
    let mut failures = Vec::new();
    for seed in 0..300 {
        let bytes = SplitMix(seed).bytes(384);
        let scenario = input(&bytes);
        let outcome = std::panic::catch_unwind(|| run(scenario.clone()));
        if let Err(payload) = outcome {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default();
            failures.push(format!("seed {seed}: {message}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} failing seeds:\n{}",
        failures.len(),
        failures
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
