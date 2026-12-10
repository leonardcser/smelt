//! An agent that reads files to answer one question.
//!
//! ```sh
//! ANTHROPIC_API_KEY=... cargo run -p smelt-kernel --example minimal_agent -- "What is in Cargo.toml?"
//! ```
//!
//! `SMELT_MODEL` picks the model.

use futures_util::future::BoxFuture;
use protocol::{EngineEvent, ModelTarget, ToolOutcome};
use serde_json::json;
use smelt_kernel::{Agent, Execution, ToolCall, Tools};
use smelt_llm::{FunctionSchema, ToolDefinition};
use std::io::Write;

struct ReadFile;

impl Tools for ReadFile {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition::new(FunctionSchema {
            name: "read_file".into(),
            description: "Read a UTF-8 file from the working directory.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
        })]
    }

    fn execution(&self, name: &str) -> Option<Execution> {
        (name == "read_file").then_some(Execution::Concurrent)
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutcome> {
        let path = call.args["path"].as_str().unwrap_or_default();
        Box::pin(std::future::ready(match std::fs::read_to_string(path) {
            Ok(text) => ToolOutcome::ok(text),
            Err(err) => ToolOutcome::error(format!("{path}: {err}")),
        }))
    }
}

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
    let question = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let model = ModelTarget::new(
        "anthropic",
        "https://api.anthropic.com/v1",
        std::env::var("ANTHROPIC_API_KEY").expect("set ANTHROPIC_API_KEY"),
        std::env::var("SMELT_MODEL").unwrap_or_else(|_| "claude-sonnet-4-5".into()),
    );
    let mut agent = Agent::new(model)
        .system_prompt("You are a helpful assistant. Read files to answer.")
        .tools(ReadFile);
    agent.send(question, &print_event).await;
    println!();
}
