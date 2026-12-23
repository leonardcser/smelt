//! Run with `--no-default-features --example inference -- 'a short question'`.
use smelt_sdk::{model_from_env, Client};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = std::env::args().nth(1).ok_or("provide a question")?;
    let answer = Client::new()
        .agent(&model_from_env(None)?)
        .system_prompt("Answer in a single sentence.")
        .temperature(0.0)
        .max_tokens(64)
        .ask(&[], input)
        .timeout(Duration::from_secs(15))
        .text()
        .await?;
    println!("{answer}");
    Ok(())
}
