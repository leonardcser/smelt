//! `smelt.engine` - engine state, cancel, auxiliary asks, command turns and request hooks.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::ask::{self, AskRequest};
use smelt_core::lua::doc::Tier;
use smelt_core::lua::lua_type::LuaCallback;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::LuaShared;
use std::sync::Arc;

/// Engine state returned by `smelt.engine.state`. Scoped to the current session.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.State")]
pub struct LuaEngineState {
    /// Whether a turn is being prepared, persisted, executed or finalized.
    pub turn_active: bool,
    /// Single-use identity of the latest continuable turn, if one exists. A
    /// new turn, cancellation or session change invalidates it.
    pub continuation_token: Option<u64>,
    /// Whether automatic turn dispatch is stopped after an error or cancellation.
    pub paused: bool,
    /// Provider error kind, or `"cancelled"` after a user cancellation.
    pub error_kind: Option<String>,
    /// Provider-supplied reset time in Unix milliseconds, if known.
    pub retry_at_ms: Option<u64>,
    /// Name of the custom command the paused turn runs for, or `nil` for a plain request.
    pub command: Option<String>,
}

impl mlua::IntoLua for LuaEngineState {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        let table = lua.create_table()?;
        table.set("turn_active", self.turn_active)?;
        table.set("continuation_token", self.continuation_token)?;
        table.set("paused", self.paused)?;
        table.set("error_kind", self.error_kind)?;
        table.set("retry_at_ms", self.retry_at_ms)?;
        table.set("command", self.command)?;
        Ok(mlua::Value::Table(table))
    }
}

/// One text-only message used by request hooks that exchange plain
/// user/assistant rows.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskMessage")]
pub struct LuaAskMessage {
    /// Either `"user"` or `"assistant"`. Other roles are silently dropped.
    pub role: String,
    /// Message body as plain text.
    pub content: String,
}

/// One assistant tool call returned by `smelt.engine.ask`. Matches the
/// provider wire shape.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskToolCall")]
pub struct LuaAskToolCall {
    /// Stable provider-generated call id.
    pub id: String,
    /// Always `"function"`.
    #[lua(rename = "type")]
    pub call_type: String,
    /// Tool name and arguments.
    pub function: LuaAskFunctionCall,
}

/// Function payload inside an `AskToolCall`.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskFunctionCall")]
pub struct LuaAskFunctionCall {
    /// Tool/function name.
    pub name: String,
    /// JSON arguments string.
    pub arguments: String,
}

/// Structured assistant reply delivered to `smelt.engine.ask` callbacks on
/// success. The live table may also carry provider-specific
/// `reasoning_details` blocks when the model returned them.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskResponse")]
pub struct LuaAskResponseTable {
    /// Always `"assistant"` for successful ask replies.
    pub role: String,
    /// Assistant text content when present.
    pub content: Option<String>,
    /// Flattened reasoning text when present.
    pub reasoning_content: Option<String>,
    /// Structured tool calls emitted by the model, if any.
    pub tool_calls: Option<Vec<LuaAskToolCall>>,
}

/// Front-matter override block accepted by
/// `smelt.engine.submit_command`. Mirrors what plugin commands set in
/// their markdown header.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.engine.CommandOverrides")]
pub struct LuaCommandOverrides {
    /// Force a specific provider for this command's turn.
    pub provider: Option<String>,
    /// Force a specific model id.
    pub model: Option<String>,
    /// Sampling temperature override.
    pub temperature: Option<f64>,
    /// Nucleus-sampling cutoff override.
    pub top_p: Option<f64>,
    /// Top-k sampling cutoff override.
    pub top_k: Option<u32>,
    /// Minimum-probability cutoff override.
    pub min_p: Option<f64>,
    /// Repeat-penalty override.
    pub repeat_penalty: Option<f64>,
    /// Reasoning-effort override. Known and provider-defined string labels are accepted.
    pub reasoning_effort: Option<String>,
}

impl From<LuaCommandOverrides> for smelt_core::custom_commands::CommandOverrides {
    fn from(o: LuaCommandOverrides) -> Self {
        Self {
            provider: o.provider,
            model: o.model,
            temperature: o.temperature,
            top_p: o.top_p,
            top_k: o.top_k,
            min_p: o.min_p,
            repeat_penalty: o.repeat_penalty,
            reasoning_effort: o.reasoning_effort,
        }
    }
}

/// Spec for `smelt.engine.submit_command`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.CommandSpec")]
pub struct LuaCommandSpec {
    /// Command id, the `/name` without the slash.
    pub name: String,
    /// Prompt body sent as the user message.
    pub body: String,
    /// Transcript label. Defaults to `name`.
    pub display: Option<String>,
    /// Per-turn sampling and model overrides.
    pub overrides: Option<LuaCommandOverrides>,
    /// Continue the most recent completed turn instead of queuing: start only
    /// while idle and when this matches `state().continuation_token`. The work
    /// elapsed timer then carries forward from that turn.
    pub continuation_token: Option<u64>,
}

/// Structured JSON-output specification for `smelt.engine.ask`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskResponseFormat")]
pub struct LuaAskResponseFormat {
    /// Schema name (used by some providers as the response_format label).
    pub name: String,
    /// JSON schema describing the expected response shape. Accepts a Lua
    /// table that converts to a JSON value.
    pub schema: mlua::Table,
}

/// Typed error table delivered to `on_response` when the underlying
/// provider call fails. `kind` is a stable string the caller can branch
/// on; `message` is a human-readable single-line description. The
/// struct exists purely as a doc / LuaCATS schema target - the actual
/// table is serialized by the shared auxiliary callback dispatcher.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskError")]
pub struct LuaAskErrorTable {
    /// One of `"network" | "rate_limited" | "quota" | "invalid_response" | "empty_answer" | "context_window" | "cyber_policy" | "cancelled" | "other"`.
    pub kind: String,
    /// Human-readable single-line description (newlines collapsed to spaces).
    pub message: String,
}

/// Request object passed to `smelt.engine.on_prepare_request`.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.PrepareRequest")]
pub struct LuaPrepareRequest {
    /// Model-visible conversation excluding the system prompt.
    pub messages: Vec<LuaAskMessage>,
    /// Conservative token estimate for the request about to be sent,
    /// including system prompt, messages, and tool definitions.
    pub estimated_tokens: u32,
    /// Active-context estimate for auto-compaction. When a provider has
    /// reported context usage, this starts from that server-observed count
    /// and adds only local messages appended after the matching token
    /// snapshot. After a compaction checkpoint and before the next provider
    /// usage report, this starts from the checkpoint's post-compaction
    /// estimate. Before either baseline exists, it equals `estimated_tokens`.
    pub estimated_context_tokens: u32,
    /// Structured breakdown explaining how `estimated_context_tokens` was
    /// computed.
    pub context_estimate: LuaPrepareContextEstimate,
}

/// Token accounting breakdown passed inside `smelt.engine.PrepareRequest`.
#[allow(dead_code)]
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.PrepareContextEstimate")]
pub struct LuaPrepareContextEstimate {
    /// One of `"full_request_estimate" | "provider_snapshot" |
    /// "provider_snapshot_plus_history_delta" | "checkpoint_estimate" |
    /// "checkpoint_estimate_plus_history_delta"`.
    pub source: String,
    /// Total active-context estimate used by auto-compaction.
    pub total_context_tokens: u32,
    /// Latest provider-reported active context, when available.
    #[lua(default)]
    pub provider_context_tokens: Option<u32>,
    /// Locally estimated tokens added on top of provider usage.
    pub estimated_delta_tokens: u32,
    /// History length attached to the latest token snapshot, when available.
    #[lua(default)]
    pub latest_snapshot_history_len: Option<usize>,
    /// Current session history length at the prepare hook.
    pub current_history_len: usize,
}

/// Spec for `smelt.engine.ask`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.AskSpec")]
pub struct LuaAskSpec {
    /// Inherit the current session's assembled system prompt, active tool
    /// list and reasoning effort, sharing the main turn's prompt-cache
    /// prefix. Without `messages`, the live model-visible history is
    /// inherited too. `system` must be omitted.
    pub inherit: Option<bool>,
    /// System prompt sent before the conversation. Required unless `inherit`.
    pub system: Option<String>,
    /// Prior turns. When present, this must be a sequence of full
    /// `protocol::Message`-shaped rows such as `{ role, content?,
    /// reasoning_content?, reasoning_details?, tool_calls?, tool_call_id?,
    /// is_error?, tool_metadata?, attachments? }`. Content may be text or multipart content.
    #[lua(default)]
    pub messages: Option<mlua::Table>,
    /// Single-shot question appended as a final user message after `messages`.
    pub question: Option<String>,
    /// Model reference (`"provider/model"` or a bare name resolved against
    /// the configured providers). When `nil`, falls back to the primary model.
    pub model: Option<String>,
    /// JSON-schema response constraint.
    pub response_format: Option<LuaAskResponseFormat>,
    /// Reasoning effort for the request. Provider-defined labels are accepted
    /// and must be supported by the selected model. When omitted, starts at
    /// `"off"`, or at the session's effort with `inherit`, and reconciles to
    /// the selected model's advertised levels.
    pub reasoning_effort: Option<String>,
    /// Guard from `smelt.guard(...)`. No callback fires once it is dead.
    pub guard: Option<mlua::Table>,
    /// Surface provider retry events on the main work indicator. Intended
    /// for foreground auxiliary work such as compaction.
    pub visible_retries: Option<bool>,
    /// Fires for each streamed assistant text delta when provided. The final
    /// `on_response` still fires once with the full assistant message.
    pub on_delta: Option<LuaCallback<(String,), ()>>,
    /// Discard the current streamed draft before a retry or terminal failure.
    /// Does not fire on cancellation, which preserves partial output.
    pub on_draft_rejected: Option<LuaCallback<(), ()>>,
    /// Fires once with `(response, err)`. On success `err` is `nil` and
    /// `response` is a full assistant message table;
    /// on failure `response` is `nil` and `err` is a
    /// `smelt.engine.AskError` table.
    pub on_response: Option<LuaCallback<(mlua::Value, Option<LuaAskErrorTable>), ()>>,
}

fn parse_reasoning_effort(value: Option<String>) -> LuaResult<Option<protocol::ReasoningEffort>> {
    value
        .map(|label| {
            protocol::ReasoningEffort::parse(&label)
                .ok_or_else(|| LuaError::external("reasoning effort must not be empty"))
        })
        .transpose()
}

fn custom_command(spec: LuaCommandSpec) -> smelt_core::custom_commands::CustomCommand {
    smelt_core::custom_commands::CustomCommand {
        display: spec.display.unwrap_or_else(|| spec.name.clone()),
        name: spec.name,
        body: spec.body,
        overrides: spec.overrides.map(Into::into).unwrap_or_default(),
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "engine",
        "LLM engine control - state, cancel, auxiliary asks, command turns, and request and response hooks. UiHost-only.",
        Tier::UiHost,
    )?;
    let host = LuaMod::extend_supported(lua, m.tbl.clone(), "smelt.engine", Tier::Host);
    m.live_only_fn(
        "cancel",
        "Cancel the in-flight turn or foreground/background work. During an error pause, stops automatic resume and cancels foreground busy work without discarding queued messages. If queued prompt messages are waiting during an active turn, restores them to the prompt instead of cancelling. In-flight `smelt.engine.ask` requests are unaffected and may still fire callbacks unless their guard is dead.",
        &[],
        |_, ()| -> LuaResult<()> {
            crate::lua::with_agent_host(|host| host.cancel_engine_work());
            Ok(())
        },
    )?;
    m.fn_(
        "state",
        "Return the engine state for the current session: whether a turn is active, the latest continuation token and the error pause. See `smelt.engine.State`.",
        &[],
        |_, ()| {
            let (turn_active, (token, pause, command)) = crate::lua::try_with_agent_host(|host| {
                (host.turn_lifecycle_is_active(), host.continuation_state())
            })
            .unwrap_or_default();
            Ok(LuaEngineState {
                turn_active,
                continuation_token: token,
                paused: pause.is_some(),
                error_kind: pause.and_then(|pause| pause.kind).map(|kind| kind.as_str().to_string()),
                retry_at_ms: pause.and_then(|pause| pause.retry_at_ms),
                command: pause.and(command),
            })
        },
    )?;
    {
        let shared = Arc::clone(shared);
        m.private_fn(
            "__set_scheduled_continuation",
            &["session_id", "token"],
            move |_, (session_id, token): (String, Option<u64>)| -> LuaResult<()> {
                *shared.scheduled_continuation.lock().unwrap() =
                    token.map(|token| (session_id, token));
                Ok(())
            },
        )?;
    }
    // Resumes the paused conversation with its command-scoped overrides,
    // without a user message. False when the token is stale, the session is
    // not paused, or busy work or a modal blocks execution.
    m.private_live_only_fn(
        "__resume_paused",
        &["token"],
        |_, token: u64| -> LuaResult<bool> {
            Ok(crate::lua::with_agent_host(|host| {
                host.resume_paused_turn(token)
            }))
        },
    )?;
    host.fn_(
        "summary_prefix",
        "Return the canonical compaction-summary prefix used when a checkpoint summary is represented as a user message.",
        &[],
        |_, ()| Ok(protocol::COMPACTION_SUMMARY_PREFIX.trim_end().to_string()),
    )?;
    {
        let s = shared.clone();
        type ReplyCb = LuaCallback<(mlua::Value,), ()>;
        type HookCb = LuaCallback<(Vec<LuaAskMessage>, ReplyCb), ()>;
        host.fn_(
            "on_context_limit",
            "Register a recovery hook the engine calls when a provider returns a context-window error mid-turn. `hook` receives the conversation so far (excluding the system prompt) and a `reply` callback the hook MUST call exactly once - with `{ action = \"replace\", messages = messages }` (engine swaps it in and retries the turn), `{ action = \"abort\", message = message }` (engine aborts with that terminal error), or `nil` / `{ action = \"continue\" }` (engine continues without recovery). The first registered hook to call `reply` wins; later hooks are ignored. Returns a `Reg` whose `:remove()` drops the hook. Bundled `compact.lua` registers a hook that runs the standard summarization flow.",
            &["hook"],
            move |lua, hook: HookCb| -> LuaResult<smelt_core::lua::reg::LuaReg> {
                let id = s.hooks.context_limit.register(lua, hook.into_inner(), "")?;
                Ok(s.hooks.context_limit.reg_for(id))
            },
        )?;
    }
    {
        let s = shared.clone();
        type ReplyCb = LuaCallback<(mlua::Value,), ()>;
        type HookCb = LuaCallback<(LuaPrepareRequest, ReplyCb), ()>;
        host.fn_(
            "on_prepare_request",
            "Register a hook the engine calls immediately before each provider request. `hook` receives `{ messages, estimated_tokens, estimated_context_tokens }` and a `reply` callback the hook MUST call exactly once - with `{ action = \"replace\", messages = messages }` (engine swaps it in before sampling), `{ action = \"replace\", source = \"model_history\" }` (engine uses the current checkpointed session model history), `{ action = \"abort\", message = message }` (engine aborts with that terminal error), or `nil` / `{ action = \"continue\" }` (engine sends the original request). `messages` is built lazily when the hook reads it. Returns a `Reg` whose `:remove()` drops the hook.",
            &["hook"],
            move |lua, hook: HookCb| -> LuaResult<smelt_core::lua::reg::LuaReg> {
                let id = s.hooks.prepare_request.register(lua, hook.into_inner(), "")?;
                Ok(s.hooks.prepare_request.reg_for(id))
            },
        )?;
    }
    {
        let s = shared.clone();
        host.fn_(
            "on_response",
            "Register a hook the engine calls with each assistant message once it is fully assembled, before it joins the history. `message` has the usual `{ role = \"assistant\", content?, tool_calls? }` shape; return a replacement table to change it, anything else keeps it. Hooks run in registration order, each seeing the previous replacement. Returns a `Reg` whose `:remove()` drops the hook. To observe streaming, use `smelt.events.on(\"stream_delta\", ...)`.",
            &["hook"],
            move |lua, hook: LuaCallback<(mlua::Value,), mlua::Value>| -> LuaResult<smelt_core::lua::reg::LuaReg> {
                let id = s.hooks.response.register(lua, hook.into_inner(), "")?;
                Ok(s.hooks.response.reg_for(id))
            },
        )?;
    }
    m.live_only_fn(
        "submit_command",
        "Start an agent turn from a Lua-defined custom command (`/name`). Queues behind the active turn when the agent is already running and returns `true`. With `spec.continuation_token`, starts only while idle and when the token matches the most recent completed turn, and returns `false` otherwise instead of queuing. See `smelt.engine.CommandSpec`.",
        &["spec"],
        |_, spec: LuaCommandSpec| -> LuaResult<bool> {
            let continuation_token = spec.continuation_token;
            let command = custom_command(spec);
            Ok(crate::lua::with_agent_host(|host| match continuation_token {
                Some(token) => host.submit_custom_command_continuation(command, token),
                None => {
                    host.submit_custom_command(command);
                    true
                }
            }))
        },
    )?;
    {
        let s = shared.clone();
        m.live_only_fn(
            "ask",
            "Run an out-of-band LLM request without touching the main turn. `spec.system` sets the system prompt; `spec.inherit = true` instead reuses the session's system prompt, tools, reasoning effort and, without `spec.messages`, its model-visible history. `spec.model` selects an alternate model (defaults to the primary), `spec.response_format` enforces a JSON schema, and `spec.reasoning_effort` selects an effort supported by that model. `spec.on_response` fires once with `(response, err)`, where `response` is a structured assistant message table on success. Returns the request id. See `smelt.engine.AskSpec`.",
            &["spec"],
            move |lua, spec: LuaAskSpec| -> LuaResult<u64> {
                let inherit = spec.inherit.unwrap_or(false);
                let system = match (inherit, spec.system) {
                    (true, Some(_)) => {
                        return Err(LuaError::external(
                            "smelt.engine.ask: `system` and `inherit` are exclusive",
                        ))
                    }
                    (true, None) => None,
                    (false, Some(system)) if !system.is_empty() => Some(system),
                    (false, _) => {
                        return Err(LuaError::external(
                            "smelt.engine.ask: `system` must be a non-empty string",
                        ))
                    }
                };
                let messages: Vec<protocol::Message> = spec
                    .messages
                    .as_ref()
                    .map(|table| crate::lua::api::session::lua_messages_to_protocol(lua, table))
                    .unwrap_or_default();
                let reasoning_effort = parse_reasoning_effort(spec.reasoning_effort)?;
                let response_format = spec
                    .response_format
                    .map(|f| -> LuaResult<_> {
                        Ok(protocol::AskResponseFormat {
                            name: f.name,
                            schema: smelt_core::lua::value::table_to_json(lua, &f.schema)?,
                        })
                    })
                    .transpose()?;
                let (id, stream) = ask::register_callbacks(
                    &s,
                    lua,
                    ask::AskHandlers {
                        response: spec.on_response.map(LuaCallback::into_inner),
                        delta: spec.on_delta.map(LuaCallback::into_inner),
                        rejected: spec.on_draft_rejected.map(LuaCallback::into_inner),
                        guard: spec.guard,
                    },
                )?;
                let request = AskRequest {
                    id,
                    messages,
                    model: spec.model,
                    question: spec.question,
                    response_format,
                    reasoning_effort,
                    stream,
                    visible_retries: spec.visible_retries.unwrap_or(false),
                    inherited: None,
                };
                let dispatch = crate::lua::try_with_agent_host(|host| match system {
                    Some(system) => host.dispatch_engine_ask(system, request),
                    None => host.dispatch_inherited_engine_ask(request),
                })
                .unwrap_or_else(|| Err("app not initialized".into()));
                if let Err(error) = dispatch {
                    ask::remove_callbacks(&s, id);
                    return Err(LuaError::external(format!("smelt.engine.ask: {error}")));
                }
                Ok(id)
            },
        )?;
    }

    Ok(())
}
