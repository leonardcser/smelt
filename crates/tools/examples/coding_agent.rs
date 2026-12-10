//! A headless coding agent: it reads, searches and edits the files in the
//! current directory to do one task.
//!
//! ```sh
//! ANTHROPIC_API_KEY=... cargo run -p smelt-tools --example coding_agent -- "Add a README"
//! ```
//!
//! `SMELT_MODEL` picks the model.

use protocol::{EngineEvent, ModelTarget};
use serde_json::json;
use smelt_kernel::Agent;
use smelt_tools::Toolset;
use std::io::Write;

fn print_event(event: EngineEvent) {
    match event {
        EngineEvent::TextDelta { delta } => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        EngineEvent::ToolStarted {
            tool_name, args, ..
        } => eprintln!("\n> {tool_name} {}", json!(args)),
        EngineEvent::TurnError { message, .. } => eprintln!("\nerror: {message}"),
        _ => {}
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let task = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let model = ModelTarget::new(
        "anthropic",
        "https://api.anthropic.com/v1",
        std::env::var("ANTHROPIC_API_KEY").expect("set ANTHROPIC_API_KEY"),
        std::env::var("SMELT_MODEL").unwrap_or_else(|_| "claude-sonnet-4-5".into()),
    );
    let cwd = std::env::current_dir().expect("current directory");
    let mut agent = Agent::new(model)
        .system_prompt("You are a coding agent. Read files before you change them.")
        .tools(Toolset::builtin(cwd));
    agent.send(task, &print_event).await;
    println!();
}
