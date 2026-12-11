//! The smallest useful coding agent: a terminal prompt, one model and a bash
//! tool. It asks before each command. Ctrl-C stops the running turn; Ctrl-D
//! quits.
//!
//! ```sh
//! OPENAI_API_KEY=... SMELT_MODEL=gpt-5 cargo run -p smelt-sdk --example mini_agent
//! OPENAI_BASE_URL=http://localhost:11434/v1 SMELT_MODEL=qwen3 cargo run -p smelt-sdk --example mini_agent
//! ANTHROPIC_API_KEY=... cargo run -p smelt-sdk --example mini_agent
//! ```
//!
//! `OPENAI_API_KEY` or `OPENAI_BASE_URL` picks any OpenAI-compatible server.
//! Otherwise `ANTHROPIC_API_KEY` picks Anthropic, and `ANTHROPIC_BASE_URL`
//! points its requests at a proxy. `SMELT_MODEL` names the model.

use smelt_sdk::tools::{builtin::Bash, Env, Toolset};
use smelt_sdk::{Agent, BoxFuture, ModelTarget, Policy, ToolCall, ToolOutcome, TurnEvent, Verdict};
use std::io::{BufRead, Write};

const SYSTEM_PROMPT: &str = "You are a coding agent in a terminal. Use the bash tool to \
    inspect and change files in the working directory. Read before you edit, verify your \
    changes, and end with a short summary of what you did.";

/// Asks on the terminal before each command runs.
struct Confirm;

impl Policy for Confirm {
    fn check<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Verdict> {
        let command = call
            .args
            .get("command")
            .and_then(|c| c.as_str())
            .unwrap_or_default();
        eprint!("\n$ {command}\nrun? [Y/n] ");
        Box::pin(async {
            let answer = tokio::task::spawn_blocking(read_line).await.ok().flatten();
            match answer.as_deref().map(str::trim) {
                Some("" | "y" | "Y") => Verdict::Allow { message: None },
                _ => Verdict::Decline {
                    outcome: ToolOutcome::error("The user declined this command."),
                },
            }
        })
    }
}

fn show(event: TurnEvent) {
    match event {
        TurnEvent::TextDelta { delta } => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        TurnEvent::ToolOutput { line, .. } => eprintln!("  {line}"),
        TurnEvent::TurnError { message, .. } => eprintln!("\nerror: {message}"),
        _ => {}
    }
}

fn model_from_env() -> ModelTarget {
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let model = var("SMELT_MODEL");
    let (openai_base, openai_key) = (var("OPENAI_BASE_URL"), var("OPENAI_API_KEY"));
    if openai_base.is_some() || openai_key.is_some() {
        let Some(model) = model else {
            eprintln!("set SMELT_MODEL to the model the OpenAI-compatible server runs");
            std::process::exit(2);
        };
        let base = openai_base.unwrap_or_else(|| "https://api.openai.com/v1".into());
        return ModelTarget::new(
            "openai-compatible",
            base,
            openai_key.unwrap_or_default(),
            model,
        );
    }
    if let Some(key) = var("ANTHROPIC_API_KEY") {
        let base =
            var("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com/v1".into());
        let model = model.unwrap_or_else(|| "claude-sonnet-5-5".into());
        return ModelTarget::new("anthropic", base, key, model);
    }
    eprintln!("set OPENAI_API_KEY or OPENAI_BASE_URL, or ANTHROPIC_API_KEY");
    std::process::exit(2);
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
    let model = model_from_env();
    let cwd = std::env::current_dir().expect("current directory");
    let mut agent = Agent::new(model)
        .system_prompt(SYSTEM_PROMPT)
        .tools(Toolset::new(Env::new(cwd)).with(Bash))
        .policy(Confirm);

    loop {
        print!("\n> ");
        let _ = std::io::stdout().flush();
        let Some(input) = read_line() else { break };
        if input.trim().is_empty() {
            continue;
        }
        tokio::select! {
            _ = agent.send(input.trim(), &show) => println!(),
            _ = tokio::signal::ctrl_c() => eprintln!("\nstopped"),
        }
    }
}
