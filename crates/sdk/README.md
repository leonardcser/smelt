# smelt-sdk

Make model requests and build tool-using agents in Rust.

## Quick start

- **OpenAI-compatible:** set `SMELT_MODEL` and either `OPENAI_API_KEY` or `OPENAI_BASE_URL`.
- **Anthropic:** set `ANTHROPIC_API_KEY`.

In an async function:

```rust
use smelt_sdk::{model_from_env, Client};

let client = Client::new();
let model = model_from_env(None)?;

// One request, no history.
let answer = client.ask(&model, "What causes tides?").text().await?;
println!("{answer}");
```

Use `.json::<T>()` for typed JSON or `.run()` for the full message. For a system
prompt or other settings, make an agent and call `agent.ask(&[], question)`.

## Agents and history

An `Agent` holds every setting: model, system prompt, tools, limits. Your app
holds the history, a plain `Vec<HistoryItem>` you can save as JSON. These
operations take both:

```rust
let agent = client.agent(&model).system_prompt("Answer briefly.");

// Run a turn. It returns the history with the turn, even after a failure.
let first = agent.turn("Name a moon of Jupiter.").run().await;
println!("{}", first.final_text()?);
let mut next = agent.turn("How big is it?").history(first.history).run().await;
if next.result.is_err() {
    // Go on without new input.
    next = agent.resume(next.history).run().await;
}
let mut history = next.history;

// Ask a side question. The history stays as it is.
let aside = agent.ask(&history, "Which moon did I mean?").text().await?;

// Summarize the older part, now or in the background.
if let Some(summary) = agent.summarize(&history).await? {
    summary.apply(&mut history);
}
```

Agents are cheap to clone, and clones share tools, hooks and observers. Change a
setting for one turn on a clone:

```rust
let outcome = agent.clone().system_prompt(today).turn(input).run().await;
```

## Control a turn

Pass `.cancel(token)` to stop a turn, or drop its future to abandon it. To steer
a running turn, use `.controlled()`. It gives you the turn's future, which you
drive yourself, and a handle you can clone.

```rust
let (turn, handle) = agent.turn("Compare the proposals").controlled();
handle.steer(smelt_sdk::SteerId::new(1), "Focus on cost");
let outcome = turn.await;
```

`cancel()`, `steer(id, input)`, `withdraw(ids)` and `send(Control)` tell you
whether the command was queued, not whether it ran. Use a unique ID per steer
within a turn. Keep input until `TurnEvent::Steered` or `Withdrawn`. If the
turn ends first, your app decides what to do with it.

To queue work from several callers, let one task own the history:

```rust
let (queue, mut inputs) = tokio::sync::mpsc::channel::<String>(64);
tokio::spawn(async move {
    let mut history = Vec::new();
    while let Some(input) = inputs.recv().await {
        history = agent.turn(input).history(history).run().await.history;
    }
});
```

## Keep long histories short

`agent.compaction(Compaction::default())` summarizes older history when the model
rejects a request as too long, then retries. It never splits a tool exchange.

- **Earlier:** set `threshold` to `Some(Threshold::Tokens(n))` or
  `Some(Threshold::ContextPercent(p))`, which needs a known context window.
- **Kept word for word:** the latest exchange, plus older ones up to
  `keep_tokens`. A summary has to make room, so it may keep fewer.
- **Progress:** `TurnEvent::Compaction` reports when a summary starts and ends.

A turn waits for its summary. To avoid that, make one earlier, on a clone with a
lower threshold. `apply` works after more turns have run:

```rust
let early = agent.clone().compaction(Compaction {
    threshold: Some(Threshold::Tokens(100_000)),
    ..Default::default()
});
if early.needs_summary(&history) {
    let snapshot = history.clone();
    summary = Some(tokio::spawn(async move { early.summarize(&snapshot).await }));
}
```

`apply` returns `false` and changes nothing if the summarized part changed.

`Hooks::on_compact` receives the items about to be summarized, for example to
save notes. It runs beside the summary, and the history changes only after both
succeed. Handle nonfatal errors yourself and make writes idempotent.

`CompactionPrompt::Replace` replaces the summary task. `prefix` controls how
later requests introduce the summary. Store `HistoryItem::Summary`, not
rendered text.

## Add tools

Agents start without tools. Ordinary tools return JSON to the model. Add
`.terminal()` to return a successful result directly to your app without
another model request, as in [decision.rs](examples/decision.rs):

```rust
let tool = Tool::sync("decide", "Decide whether to notify", decide)?.terminal();
let agent = client.agent(&model).tools(tool).require_terminal_tool();
let outcome = agent.turn("The train leaves in ten minutes.").run().await;
let decision: Decision = outcome.tool_result()?;
```

Without `.require_terminal_tool()`, the model can also answer with text.
With it, text triggers up to two retries within the round budget. Only a
successful terminal call completes the turn.
Terminal calls must stand alone. Mixed batches are rejected before execution.
History and events show the arguments and acknowledgement, not the terminal value.

<details>
<summary>Writing a tool handler</summary>

- `Tool::sync` runs short synchronous handlers inline, not on a blocking thread.
- `Tool::new` takes an async handler `(args, context: TurnContext) -> Result<T, E>`. Capture
  shared state in a closure. Execution is sequential unless marked `.concurrent()`.
- Arguments must be objects. Derive `Deserialize` and `schemars::JsonSchema`.
  Tagged enums expose shared required fields and optional variant fields.
  Serde validates the variant; the handler checks business rules.
- For streaming or custom output, implement `Tools`. Declare terminal tools via
  `is_terminal`. Return `ToolResult::Json` or `ToolOutcome` text. Either kind
  of tool can return `ToolOutcome::error(...).into()` for model correction.

</details>

## Handle results

`outcome.result` is `Result<Completion, TurnError>`. Success means an assistant
answer, terminal tool or hook finish. Errors distinguish interruption, budget
exhaustion and failure.

`final_text()` and `tool_result::<T>()` read only this turn's completed result.
They wrap turn errors in `OutcomeError::Turn`. Type and decoding errors leave
`outcome.result` unchanged.

`outcome.stats.tool_calls` counts calls within budget. `tools_rejected` counts
calls rejected before they started. `tools_started` includes failures and
interruptions, so it doesn't prove a tool changed anything. Cancellation can
leave a call in neither group.

**Truncated responses fail.** Usage counts and partial text stays in history,
but no tools from that response run. A truncated summary never replaces history.

## Configure an agent

Limits are opt-in: `agent.budget(Budget::new().max_rounds(4).max_tool_calls(10))`.
**Session IDs don't store history.** Pass `.history(history)`.

<details>
<summary>Per-turn limits and cancellation</summary>

- **Rounds:** main requests and corrections count. HTTP retries, one context-repair
  retry and summaries don't. The last allowed round can finish.
- **Tool calls:** the whole batch must fit. Admitted calls count even if denied.
- **Timeout:** `.timeout(duration)` includes hooks, tools and compaction.
  Cancellation is cooperative. Pass `context.cancel` to child work. It can't undo side effects.

</details>

<details>
<summary>Sessions, turn IDs and events</summary>

- `agent.session_id(key)` names the conversation and sets the provider cache key.
- Turns have ID `1` unless you set `.turn_id(id)`.
- `.on_event(|context, event| ...)` receives the session ID and optional turn ID.
  Summaries inside a turn share its ID. `ask` and `summarize` have none.
- `agent.turn(input).on_event(|event| activity.push(event.clone()))` can borrow
  a local vector. `TurnEvent::ToolFinished` includes `tool_name` and `result`.
- `TurnContext` carries both IDs and cancellation. Typed tools and turn hooks
  receive it directly; policies and low-level tools use `call.context`.

</details>

<details>
<summary>Combining tools, policies, hooks and observers</summary>

Scalar options replace earlier values. `.tools()`, `.policy()`, `.hooks()` and
`.on_event()` add components in order.

- For duplicate tool names, the first source wins. `Tools::only` limits discovery and execution.
- Policies stop at the first denial. Hooks stop at the first non-continue decision.
  Response and tool result edits apply in order.

</details>

<details>
<summary>Clients and lower-level APIs</summary>

Reuse one `Client` per transport. Clones share the connection pool.
`Client::from(provider_client)` accepts a configured `llm::ProviderClient`.
`ModelTarget` selects model settings, not a session.

`smelt_sdk` exposes `llm` (providers), `protocol` (wire types) and `kernel`
(direct requests and steering via `kernel::run(turn, services, controls)`).

</details>

## Features and examples

- `typed-tools` (default): [schema-derived tools](examples/decision.rs).
- `default-features = false`: [inference](examples/inference.rs) and agents using `Tools` directly.
- `mcp`: connect to MCP servers.
- `tools`: built-in coding tools. [mini_agent](examples/mini_agent.rs) and
  [headless](examples/headless.rs) **run shell commands without confirmation**.
  Use them only in a trusted workspace.
