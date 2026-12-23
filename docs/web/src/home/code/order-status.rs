fn status(order: Order, _: TurnContext) -> Result<String, String> {
    Ok(format!("Order {} ships tomorrow", order.id))
}

let agent = Client::new()
    .agent(&model_from_env(None)?)
    .tools(Tool::sync("status", "Look up an order", status)?);

let reply = agent.turn("Where is order 1042?").run().await;
println!("{}", reply.final_text()?);
