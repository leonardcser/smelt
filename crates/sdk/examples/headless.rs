//! A coding agent for scripts: it works on one task with a bash tool that
//! runs every command without asking, prints its answer and exits.
//!
//! ```sh
//! ANTHROPIC_API_KEY=... cargo run -p smelt-sdk --example headless -- "make the tests pass"
//! echo "make the tests pass" | OPENAI_API_KEY=... cargo run -p smelt-sdk --example headless -- --model gpt-5 --max-steps 30
//! ```
//!
//! The task is the arguments, or stdin when there are none. Commands and
//! their output go to stderr, the answer to stdout. `--model` names the
//! model (`smelt_sdk::model_from_env` describes the provider variables) and
//! `--max-steps` stops the agent after that many commands. It exits 1 when
//! the task fails or hits the limit, and 2 on bad usage.

use smelt_sdk::tools::{builtin::Bash, Env, Toolset};
use smelt_sdk::{model_from_env, Agent, Compaction, Content, HistoryItem, TurnEvent};
use std::io::Read;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::Notify;

const SYSTEM_PROMPT: &str = "You are a coding agent working alone on a task. Use the bash \
    tool to inspect and change files in the working directory. Read before you edit, verify \
    your changes, and end with a short summary of what you did.";

const USAGE: &str = "usage: headless [--model NAME] [--max-steps N] [TASK...]";

struct Options {
    model: Option<String>,
    max_steps: Option<u32>,
    task: String,
}

fn parse_args() -> Result<Options, String> {
    let mut options = Options {
        model: None,
        max_steps: None,
        task: String::new(),
    };
    let mut words = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" => options.model = Some(args.next().ok_or("--model needs a name")?),
            "--max-steps" => {
                let steps = args.next().and_then(|n| n.parse().ok());
                options.max_steps = Some(steps.ok_or("--max-steps needs a number")?);
            }
            "-h" | "--help" => return Err(USAGE.into()),
            _ => words.push(arg),
        }
    }
    options.task = if words.is_empty() {
        let mut task = String::new();
        std::io::stdin()
            .read_to_string(&mut task)
            .map_err(|error| error.to_string())?;
        task
    } else {
        words.join(" ")
    };
    if options.task.trim().is_empty() {
        return Err(USAGE.into());
    }
    Ok(options)
}

fn exit_with(code: i32, message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(code);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let options = parse_args().unwrap_or_else(|error| exit_with(2, error));
    let model = model_from_env(options.model).unwrap_or_else(|error| exit_with(2, error));
    let cwd = std::env::current_dir().expect("current directory");
    let mut agent = Agent::new(model)
        .system_prompt(SYSTEM_PROMPT)
        .tools(Toolset::new(Env::new(cwd)).with(Bash { background: false }))
        .compaction(Compaction::default());

    let steps = AtomicU32::new(0);
    let limit_reached = Notify::new();
    let show = |event: TurnEvent| match event {
        TurnEvent::ToolStarted { args, .. } => {
            let command = args.get("command").and_then(|c| c.as_str());
            eprintln!("$ {}", command.unwrap_or_default());
        }
        TurnEvent::ToolOutput { line, .. } => eprintln!("  {line}"),
        TurnEvent::ToolFinished { .. } => {
            let done = steps.fetch_add(1, Ordering::Relaxed) + 1;
            if options.max_steps.is_some_and(|max| done >= max) {
                limit_reached.notify_one();
            }
        }
        _ => {}
    };

    let outcome = tokio::select! {
        outcome = agent.send(options.task.trim(), &show) => outcome,
        _ = limit_reached.notified() => exit_with(1, "stopped: reached --max-steps"),
    };
    if let Some(error) = outcome.error {
        exit_with(
            1,
            format!("error ({}): {}", error.kind.as_str(), error.message),
        );
    }
    if let Some(HistoryItem::Assistant(step)) = outcome.history.last() {
        println!(
            "{}",
            step.content
                .as_ref()
                .map(Content::text_content)
                .unwrap_or_default()
        );
    }
}
