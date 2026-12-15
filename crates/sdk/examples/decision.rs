//! Run with `cargo run -p smelt-sdk --example decision`.
#[cfg(feature = "typed-tools")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use smelt_sdk::{model_from_env, Budget, Client, Tool};

    #[derive(Deserialize, Serialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        notify: bool,
        reason: String,
    }

    fn decide(decision: Decision, _: smelt_sdk::TurnContext) -> Result<Decision, &'static str> {
        if decision.reason.trim().is_empty() {
            return Err("reason required");
        }
        Ok(decision)
    }

    let tools = Tool::sync("decide", "Decide whether to notify", decide)?.terminal();
    let agent = Client::new()
        .agent(&model_from_env(None)?)
        .system_prompt("Call decide exactly once. Notify only about urgent events.")
        .budget(Budget::new().max_rounds(3))
        .tools(tools)
        .require_terminal_tool();
    let outcome = agent.turn("The train leaves in ten minutes.").run().await;
    let decision: Decision = outcome.tool_result()?;
    if decision.notify {
        println!("{}", decision.reason);
    }
    Ok(())
}

#[cfg(not(feature = "typed-tools"))]
fn main() {
    eprintln!("enable typed-tools");
}
