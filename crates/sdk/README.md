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

Use `.json::<T>()` for typed JSON or `.run()` for the full message.
For follow-ups, start a conversation:

```rust
let agent = client.agent(&model).system_prompt("Answer briefly.");
let mut chat = agent.conversation();
let first = chat.send("Name a moon of Jupiter.").await;
println!("{}", first.final_text()?);
let next = chat.send("How big is it?").await;
println!("{}", next.final_text()?);
```

`chat.send()` keeps history and returns `&Outcome`. To manage history yourself,
use `agent.turn(input).history(history).run().await`. You get an owned `Outcome`
with updated history even on failure.

## Control a turn or queue work

Use `.controlled()` to get a turn future and a cloneable handle. Drive the
future yourself. Your UI or another task can control only that turn.

```rust
let (turn, handle) = agent.turn("Compare the proposals").controlled();
handle.steer(smelt_sdk::SteerId::new(1), "Focus on cost");
let outcome = turn.await;
```

`cancel()`, `steer(id, input)`, `withdraw(ids)` and `send(Control)` tell you
whether the command was queued, not whether it ran. Use a unique ID per steer
within a turn. Keep input until `TurnEvent::Steered` or `Withdrawn`. If the
turn ends first, your app decides what to do with it.

For multiple callers, start a session and run its driver:

```rust
let (session, driver) = agent.session();
let task = tokio::spawn(driver);
drop(session.submit("Summarize both proposals").await?); // Fire and forget.
let receipt = session.submit("Which costs less?").await?;
println!("{}", receipt.wait().await?.final_text()?);
let aside = session.ask("What assumptions did you make?").await?;
drop(session);
let last = task.await?;
```

- **Share:** Clone `session` for one conversation. For separate conversations on one `Arc<Agent>`, use `Session::new(agent.clone(), "chat-id")`. The ID covers turns and side questions.
- **Queue:** `submit` waits for space, not execution. Turns run in order. Withdrawing a queued input frees its slot immediately. Clones of a receipt can `wait()` repeatedly for the same `Arc<Outcome>`.
- **Control:** `receipt.state()` reports the submission's own progress. `receipt.cancel()` withdraws queued input without issuing a turn ID, or requests cancellation of its running turn. A withdrawn receipt returns `WaitError::Withdrawn`. A running turn still returns its outcome.
- **Inspect:** `active()` returns the current turn handle. `last()` returns the latest outcome. History includes failed and interrupted turns.
- **Stop:** Drop all session handles to finish accepted turns. Drop the driver to stop and close pending receipts.

`session.ask` and `chat.ask` use history through the last finished turn at
call time. They don't wait for the active turn, offer tools or change history.
Use `agent.ask(&history, question)` to supply your own history.

## Resume a conversation

`chat.snapshot()` and `session.snapshot()` return a serializable `ConversationState`.
Save it in your own store. It holds settled history and the last issued turn ID.
An active turn reserves its ID, but its work isn't saved. Queued inputs, model
settings and credentials aren't saved either.

```rust
let saved = chat.snapshot();
let (session, driver) = agent.session_from(saved);
let task = tokio::spawn(driver);
```

For sequential chat, use `agent.conversation_from(saved)`. For a shared agent,
use `Session::from_state(agent.clone(), "chat-id", saved)`. Set the session ID
separately. `ask` sees restored history immediately. `last()` stays `None`
until the first new turn finishes.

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
**Session IDs don't store history.** Pass `.history(history)` or use a conversation.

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

- `.session_id(key)` sets the provider cache key. Requests can override the agent's default.
- Conversations number turns automatically. Independent turns default to `1` unless you set `.turn_id(id)`.
- `.on_event(|context, event| ...)` receives the session ID and optional turn ID.
  Automatic summaries share the turn ID. Manual compaction and `ask` have none.
- `agent.turn(input).on_event(|event| activity.push(event.clone()))` can borrow
  a local vector. `TurnEvent::ToolFinished` includes `tool_name` and `result`.
- `TurnContext` carries both IDs and cancellation. Typed tools and turn hooks
  receive it directly; policies and low-level tools use `call.context`.

</details>

<details>
<summary>Compacting long histories</summary>

`agent.compaction(Compaction::default())` enables context-limit recovery without
splitting tool exchanges. To summarize earlier, set `threshold` to
`Some(Threshold::Tokens(n))` or `Some(Threshold::ContextPercent(p))` (requires a
known context window). `agent.compact(&mut history).await?` runs it manually.

- `Hooks::before_compact` receives the exact history prefix and reason once
  per plan, not per retry. Errors block replacement. Handle nonfatal errors
  locally and make writes idempotent: summarization can still fail.
- `CompactionPrompt::Replace` replaces the final task message. `prefix` controls
  how future requests display the summary. Store `HistoryItem::Summary`, not
  rendered text, to identify summaries even without a prefix.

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
