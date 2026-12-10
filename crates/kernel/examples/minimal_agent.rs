//! A one-turn agent that can read files.
//!
//! ```sh
//! ANTHROPIC_API_KEY=... cargo run -p smelt-kernel --example minimal_agent -- "What is in Cargo.toml?"
//! ```
//!
//! `SMELT_MODEL` picks the model.

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use protocol::clock::RealClock;
use protocol::{
    AgentMode, Content, EngineEvent, ModelConfig, ModelHistoryCoordinates, ModelTarget,
    ReasoningEffort, RequestRuntimeConfig, StartTurnInput, ToolOutcome,
};
use serde_json::json;
use smelt_kernel::{AllowAll, Execution, NoHooks, Services, ToolCall, Tools, Turn};
use smelt_llm::{FunctionSchema, Provider, ToolDefinition};
use std::io::Write;

struct ReadFile;

impl Tools for ReadFile {
    fn definitions(&self, _mode: &AgentMode) -> Vec<ToolDefinition> {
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
        async move {
            let path = call.args["path"].as_str().unwrap_or_default();
            match std::fs::read_to_string(path) {
                Ok(text) => ToolOutcome::new(text, false, None),
                Err(err) => ToolOutcome::new(format!("{path}: {err}"), true, None),
            }
        }
        .boxed()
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
    let prompt = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let model = ModelTarget {
        model: std::env::var("SMELT_MODEL").unwrap_or_else(|_| "claude-sonnet-4-5".into()),
        api_base: "https://api.anthropic.com/v1".into(),
        api_key: std::env::var("ANTHROPIC_API_KEY").expect("set ANTHROPIC_API_KEY"),
        provider_type: "anthropic".into(),
        provider: "anthropic".into(),
        config: ModelConfig::default(),
        agent: None,
    };
    let provider = Provider::new(
        model.api_base.clone(),
        model.api_key.clone(),
        &model.provider_type,
        smelt_llm::http_client(),
    );
    let turn = Turn {
        turn_id: 1,
        session_id: String::new(),
        history: Vec::new(),
        coordinates: ModelHistoryCoordinates::canonical(),
        input: StartTurnInput::user(Content::text(prompt)),
        system_prompt: "You are a helpful assistant. Read files to answer.".into(),
        mode: AgentMode::read(),
        reasoning_effort: ReasoningEffort::default(),
        fast_mode: false,
        request_config: RequestRuntimeConfig::default(),
        model,
    };
    let services = Services {
        provider,
        clock: &RealClock,
        tools: &ReadFile,
        policy: &AllowAll,
        hooks: &NoHooks,
        events: &print_event,
    };
    // Nothing steers this turn; a host would keep the sender to cancel or
    // steer it while it runs.
    let (_controls_tx, mut controls) = tokio::sync::mpsc::unbounded_channel();

    smelt_kernel::run(turn, services, &mut controls).await;
    println!();
}
