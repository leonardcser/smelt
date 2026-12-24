//! Decode, replay, shrink and step through fuzz inputs for any target.
//!
//! ```text
//! fuzz_tool list
//! fuzz_tool decode <target> <artifact>
//! fuzz_tool replay <target> <case.json> [--trace]
//! fuzz_tool shrink <target> <in.json> <out.json>
//! fuzz_tool explore <target> <seed> <seconds> <artifacts> <current>
//! fuzz_tool play <case.json>
//! ```
//!
//! `decode` prints the JSON form of a raw libFuzzer artifact, decoded exactly
//! as `fuzz_target!` does. `replay` and `shrink` run inputs in-process; a run
//! fails when any thread panics, and its last stderr line is
//! `fingerprint: <file>:<line>:<col>: <message>`. `shrink` keeps only
//! candidates with the original fingerprint. `explore` runs random inputs for
//! some seconds, saves one input per new failure in the `<artifacts>` directory
//! and prints each event as a line of JSON; the file `<current>` holds the input
//! that is running. `play` steps through a
//! `smelt_loop` scenario in the terminal.
//!
//! Exit codes: 0 success, 1 when the operation's answer is negative (bytes do
//! not decode, the case fails, nothing to shrink), 2 for usage errors and
//! inputs that cannot be read or are not valid for the target.

use serde_json::Value;
use smelt_fuzz::targets::smelt_loop;
use smelt_fuzz::{capture, explore, shrink, Replay, Target, TARGETS};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use std::{env, fs};

const USAGE: &str = "usage:
  fuzz_tool list
  fuzz_tool decode <target> <artifact>
  fuzz_tool replay <target> <case.json> [--trace]
  fuzz_tool shrink <target> <in.json> <out.json>
  fuzz_tool explore <target> <seed> <seconds> <artifacts> <current>
  fuzz_tool play <case.json>";

/// A failed command: the message for stderr and the exit code.
struct Failure(u8, String);

impl Failure {
    fn usage(message: impl Into<String>) -> Self {
        Self(2, message.into())
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["list"] => {
            for target in TARGETS {
                println!("{}", target.name);
            }
            Ok(())
        }
        ["decode", target, artifact] => decode(target, artifact),
        ["replay", target, case] => replay(target, case, false),
        ["replay", target, case, "--trace"] | ["replay", target, "--trace", case] => {
            replay(target, case, true)
        }
        ["shrink", target, input, output] => shrink(target, input, output),
        ["explore", target, seed, seconds, artifacts, current] => {
            explore(target, seed, seconds, artifacts, current)
        }
        ["play", case] => play(case),
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(Failure::usage(USAGE)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure(code, message)) => {
            eprintln!("{message}");
            ExitCode::from(code)
        }
    }
}

fn find_target(name: &str) -> Result<&'static Target, Failure> {
    smelt_fuzz::target(name).ok_or_else(|| {
        Failure::usage(format!(
            "error: unknown target {name:?}; `fuzz_tool list` prints the registered targets"
        ))
    })
}

fn read_json(path: &str) -> Result<Value, Failure> {
    let text =
        fs::read_to_string(path).map_err(|e| Failure::usage(format!("error: read {path}: {e}")))?;
    serde_json::from_str(&text).map_err(|e| Failure::usage(format!("error: parse {path}: {e}")))
}

fn decode(target: &str, artifact: &str) -> Result<(), Failure> {
    let target = find_target(target)?;
    let bytes =
        fs::read(artifact).map_err(|e| Failure::usage(format!("error: read {artifact}: {e}")))?;
    let value = (target.decode)(&bytes)
        .map_err(|e| Failure(1, format!("error: decode {artifact}: {e}")))?;
    println!("{}", pretty(&value));
    Ok(())
}

fn replay(target: &str, case: &str, trace: bool) -> Result<(), Failure> {
    let target = find_target(target)?;
    let value = read_json(case)?;
    let outcome = if !trace {
        target.replay(value)
    } else if target.name == "smelt_loop" {
        replay_traced(value)
    } else {
        eprintln!("warning: --trace is only supported for smelt_loop; ignoring");
        target.replay(value)
    };
    match outcome {
        Replay::Passed => {
            eprintln!("ok: {case}");
            Ok(())
        }
        Replay::Failed(fingerprint) => Err(Failure(1, format!("fingerprint: {fingerprint}"))),
        Replay::Invalid(error) => Err(Failure::usage(format!(
            "error: {case} is not a {} input: {error}",
            target.name
        ))),
    }
}

/// Replay a `smelt_loop` scenario through the normal driver, printing the
/// prompt and transcript window state after every applied op.
fn replay_traced(value: Value) -> Replay {
    let scenario: smelt_loop::Scenario = match serde_json::from_value(value) {
        Ok(scenario) => scenario,
        Err(error) => return Replay::Invalid(error.to_string()),
    };
    let labels: Vec<String> = scenario
        .ops
        .iter()
        .take(smelt_loop::MAX_OPS)
        .map(|op| format!("{op:?}"))
        .collect();
    let outcome = capture::run(|| {
        smelt_loop::run_observed(scenario, |index, app| {
            match index {
                Some(index) => eprintln!("--- op{index} {} ---", labels[index]),
                None => eprintln!("--- final render ---"),
            }
            for wid in [tui::app::PROMPT_WIN, tui::app::TRANSCRIPT_WIN] {
                let Some(win) = app.window_snapshot(wid) else {
                    continue;
                };
                eprintln!(
                    "  {:?} cpos={} src.len={} vim_mode={:?} sel_anchor={:?}",
                    wid, win.cpos, win.source_len, win.vim_mode, win.selection_anchor
                );
            }
        });
    });
    match outcome {
        Ok(()) => Replay::Passed,
        Err(fingerprint) => Replay::Failed(fingerprint),
    }
}

fn shrink(target: &str, input: &str, output: &str) -> Result<(), Failure> {
    let target = find_target(target)?;
    let value = read_json(input)?;
    capture::set_quiet(true);
    let expected = match target.replay(value.clone()) {
        Replay::Failed(fingerprint) => fingerprint,
        Replay::Passed => {
            return Err(Failure(
                1,
                format!("error: {input} passes; nothing to shrink"),
            ))
        }
        Replay::Invalid(error) => {
            return Err(Failure::usage(format!(
                "error: {input} is not a {} input: {error}",
                target.name
            )))
        }
    };
    let before = value.to_string().len();
    let shrunk = shrink::shrink(value, |candidate| {
        target.replay(candidate.clone()) == Replay::Failed(expected.clone())
    });
    capture::set_quiet(false);
    let json = format!("{}\n", pretty(&shrunk));
    fs::write(output, json).map_err(|e| Failure::usage(format!("error: write {output}: {e}")))?;
    eprintln!(
        "shrunk {input}: {before} -> {} JSON bytes; wrote {output}",
        shrunk.to_string().len()
    );
    eprintln!("fingerprint: {expected}");
    Ok(())
}

fn explore(
    target: &str,
    seed: &str,
    seconds: &str,
    artifacts: &str,
    current: &str,
) -> Result<(), Failure> {
    let target = find_target(target)?;
    let number = |text: &str| {
        text.parse()
            .map_err(|e| Failure::usage(format!("error: {text:?} is not a number: {e}")))
    };
    let options = explore::Options {
        seed: number(seed)?,
        limit: explore::Limit::Duration(Duration::from_secs(number(seconds)?)),
        artifacts: Path::new(artifacts),
        current: Path::new(current),
    };
    capture::set_quiet(true);
    explore::explore(target, &options, |event| {
        println!("{}", serde_json::json!(event));
    })
    .map_err(|e| Failure::usage(format!("error: explore {}: {e}", target.name)))
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("serialize JSON value")
}

fn play(case: &str) -> Result<(), Failure> {
    let value = read_json(case)?;
    let scenario: smelt_loop::Scenario = serde_json::from_value(value)
        .map_err(|e| Failure::usage(format!("error: {case} is not a smelt_loop input: {e}")))?;
    player::run(scenario).map_err(|e| {
        // Restore the terminal before reporting the error.
        player::restore_terminal();
        Failure(1, format!("error: {e}"))
    })
}

/// Visual replay: drive a scenario through `TestApp` against a real
/// terminal. Each step renders one frame of the actual production
/// compositor pipeline; the bottom row is reserved for a status line.
///
/// Controls (single keypress, no Enter):
///   space / →   advance one event
///   b / ←       step back one event (rebuilds from start, fast-forwards)
///   r           reset to step 0
///   s           dump the current `AppSnapshot` to stderr
///   q / Esc     quit
mod player {
    use crossterm::cursor::MoveTo;
    use crossterm::event::{self, Event, KeyCode, KeyModifiers};
    use crossterm::style::{Attribute, Print, ResetColor, SetAttribute};
    use crossterm::terminal::{
        self, disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen,
        LeaveAlternateScreen,
    };
    use crossterm::ExecutableCommand;
    use smelt_fuzz::targets::smelt_loop::{self, Scenario};
    use std::io::{self, Write};
    use tui::app::test_harness::TestApp;

    pub fn restore_terminal() {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
    }

    pub fn run(scenario: Scenario) -> io::Result<()> {
        let (term_w, term_h) = terminal::size()?;
        if term_h < 3 {
            return Err(io::Error::other("terminal too short (need >=3 rows)"));
        }

        enable_raw_mode()?;
        let mut stdout = io::stdout();
        stdout.execute(EnterAlternateScreen)?;

        let result = smelt_fuzz::runtime::with_app_runtime("visual replay", || {
            drive(&scenario, term_w, term_h)
        });

        // Always restore, even on error.
        let _ = io::stdout().execute(LeaveAlternateScreen);
        let _ = disable_raw_mode();
        result
    }

    fn drive(scenario: &Scenario, term_w: u16, term_h: u16) -> io::Result<()> {
        // Reserve the last row for the status line.
        let app_h = term_h - 1;
        let mut app = smelt_loop::build_app(scenario);
        app.set_terminal_size(term_w, app_h);
        let total = scenario.ops.len().min(smelt_loop::MAX_OPS);
        let mut step: usize = 0;
        repaint(&mut app, scenario, step, total, term_w, term_h)?;

        loop {
            let key = match event::read()? {
                Event::Key(k) => k,
                _ => continue,
            };
            let quit = key.code == KeyCode::Char('q')
                || key.code == KeyCode::Esc
                || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL));
            if quit {
                break;
            }

            let advance = matches!(key.code, KeyCode::Char(' ') | KeyCode::Right);
            let back = matches!(key.code, KeyCode::Char('b') | KeyCode::Left);
            let reset = matches!(key.code, KeyCode::Char('r'));
            let dump = matches!(key.code, KeyCode::Char('s'));

            if advance && step < total {
                let op = scenario.ops[step].clone();
                smelt_loop::apply(&mut app, op);
                step += 1;
            } else if back && step > 0 {
                step -= 1;
                app = smelt_loop::build_app(scenario);
                app.set_terminal_size(term_w, app_h);
                smelt_loop::apply_n(&mut app, scenario, step);
            } else if reset {
                step = 0;
                app = smelt_loop::build_app(scenario);
                app.set_terminal_size(term_w, app_h);
            } else if dump {
                // Push to stderr - visible after exit, doesn't disturb the
                // alt-screen view. Useful for diffing state across steps.
                eprintln!("step {step}/{total}: {:?}", app.state());
                continue;
            } else {
                continue;
            }

            repaint(&mut app, scenario, step, total, term_w, term_h)?;
        }
        Ok(())
    }

    fn repaint(
        app: &mut TestApp,
        scenario: &Scenario,
        step: usize,
        total: usize,
        term_w: u16,
        term_h: u16,
    ) -> io::Result<()> {
        app.render();
        paint_status(scenario, step, total, term_w, term_h)
    }

    fn paint_status(
        scenario: &Scenario,
        step: usize,
        total: usize,
        term_w: u16,
        term_h: u16,
    ) -> io::Result<()> {
        let status_row = term_h - 1;
        let next_label = scenario
            .ops
            .get(step)
            .map(|op| format!("next: {}", op.label()))
            .unwrap_or_else(|| "(end)".to_string());
        let line = format!(
            " step {step}/{total}  {next_label}  [space]next [b]back [r]reset [s]state [q]quit",
        );
        let truncated: String = line.chars().take(term_w as usize).collect();
        let mut stdout = io::stdout();
        stdout.execute(MoveTo(0, status_row))?;
        stdout.execute(Clear(ClearType::CurrentLine))?;
        stdout.execute(SetAttribute(Attribute::Reverse))?;
        stdout.execute(Print(truncated))?;
        stdout.execute(ResetColor)?;
        stdout.flush()
    }
}
