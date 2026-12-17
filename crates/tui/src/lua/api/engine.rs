//! `smelt.engine` turn control: cancel and command turns. Core registers the
//! rest of the module.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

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

impl From<LuaCommandOverrides> for crate::app::custom_commands::CommandOverrides {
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

fn custom_command(spec: LuaCommandSpec) -> crate::app::custom_commands::CustomCommand {
    crate::app::custom_commands::CustomCommand {
        display: spec.display.unwrap_or_else(|| spec.name.clone()),
        name: spec.name,
        body: spec.body,
        overrides: spec.overrides.map(Into::into).unwrap_or_default(),
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("engine")?, "smelt.engine", Tier::UiHost);
    m.live_only_fn(
        "cancel",
        "Cancel the in-flight turn or foreground/background work. During an error pause, stops automatic resume and cancels foreground busy work without discarding queued messages. If queued prompt messages are waiting during an active turn, restores them to the prompt instead of cancelling. In-flight `smelt.engine.ask` requests are unaffected and may still fire callbacks unless their guard is dead.",
        &[],
        |_, ()| -> LuaResult<()> {
            crate::lua::with_agent_host(|host| host.cancel_engine_work());
            Ok(())
        },
    )?;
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
    m.private_live_only_fn(
        "__prepare_command",
        &["display"],
        |lua, display: String| -> LuaResult<mlua::Function> {
            let preparation = crate::lua::with_agent_host(|host| host.prepare_command(display))
                .ok_or_else(|| mlua::Error::external("cannot queue command"))?;
            lua.create_function(move |_, spec: Option<LuaCommandSpec>| {
                crate::lua::with_agent_host(|host| {
                    host.finish_command_preparation(&preparation, spec.map(custom_command))
                });
                Ok(())
            })
        },
    )?;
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
    Ok(())
}
