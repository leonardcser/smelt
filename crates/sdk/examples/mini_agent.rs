//! The smallest useful coding agent: a terminal prompt, one model and a bash
//! tool. Every command runs without asking. Ctrl-C stops the running turn;
//! Ctrl-D quits.
//!
//! ```sh
//! OPENAI_API_KEY=... SMELT_MODEL=gpt-5 cargo run -p smelt-sdk --features tools --example mini_agent
//! OPENAI_BASE_URL=http://localhost:11434/v1 SMELT_MODEL=qwen3 cargo run -p smelt-sdk --features tools --example mini_agent
//! ANTHROPIC_API_KEY=... cargo run -p smelt-sdk --features tools --example mini_agent
//! ```
//!
//! `smelt_sdk::model_from_env` describes the variables.

use smelt_sdk::tools::{builtin::Bash, Env, Toolset};
use smelt_sdk::{model_from_env, CancellationToken, Client, Compaction, TurnEvent};
use std::io::{BufRead, Write};

const SYSTEM_PROMPT: &str = "You are a coding agent in a terminal. Use the bash tool to \
    inspect and change files in the working directory. Read before you edit, verify your \
    changes, and end with a short summary of what you did.";

fn show(_: smelt_sdk::EventContext<'_>, event: &TurnEvent) {
    match event {
        TurnEvent::TextDelta { delta } => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        TurnEvent::ToolStarted { args, .. } => {
            let command = args.get("command").and_then(|c| c.as_str());
            eprintln!("\n$ {}", command.unwrap_or_default());
        }
        TurnEvent::ToolOutput { line, .. } => eprintln!("  {line}"),
        TurnEvent::TurnError { message, .. } => eprintln!("\nerror: {message}"),
        _ => {}
    }
}

fn read_line() -> Option<String> {
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let model = model_from_env(None).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    let cwd = std::env::current_dir().expect("current directory");
    let agent = Client::new()
        .agent(&model)
        .system_prompt(SYSTEM_PROMPT)
        .tools(Toolset::new(Env::new(cwd)).with(Bash { background: false }))
        .on_event(show)
        .compaction(Compaction::default());
    let mut history = Vec::new();

    loop {
        print!("\n> ");
        let _ = std::io::stdout().flush();
        let Some(input) = read_line() else { break };
        if input.trim().is_empty() {
            continue;
        }
        let cancel = CancellationToken::new();
        let turn = agent.turn(input.trim()).history(history);
        let turn = turn.cancel(cancel.clone()).run();
        tokio::pin!(turn);
        let outcome = tokio::select! {
            outcome = &mut turn => outcome,
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\nstopped");
                cancel.cancel();
                turn.await
            }
        };
        println!();
        history = outcome.history;
    }
}
