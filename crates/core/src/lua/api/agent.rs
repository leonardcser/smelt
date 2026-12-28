//! `smelt.agent` - adjust agent-facing prompt context from Lua plugins.

use crate::lua::doc::{Home, Tier};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::LuaShared;
use mlua::prelude::*;
use std::sync::Arc;

pub(super) const SYSTEM_PROMPT_FRAGMENTS_REGISTRY: &str = "__smelt_agent_system_prompt_fragments";

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "agent",
        "Agent-facing prompt customization for Lua plugins.",
        Tier::Host,
    )?;

    m.fn_(
        "add_system_prompt",
        "Append concise guidance to the system prompt while this Lua runtime is active. Intended for plugins that register tools needing extra usage policy. Returns a `Reg` whose `:remove()` removes the fragment.",
        &["text"],
        |lua, text: String| -> LuaResult<LuaReg> {
            let fragments = match lua.named_registry_value::<mlua::Table>(SYSTEM_PROMPT_FRAGMENTS_REGISTRY) {
                Ok(table) => table,
                Err(_) => {
                    let table = lua.create_table()?;
                    lua.set_named_registry_value(SYSTEM_PROMPT_FRAGMENTS_REGISTRY, table.clone())?;
                    table
                }
            };
            let id = fragments.raw_len() + 1;
            fragments.raw_set(id, text)?;

            let lua = lua.weak();
            Ok(LuaReg::new(move || {
                let Some(lua) = lua.try_upgrade() else {
                    return false;
                };
                let Ok(fragments) =
                    lua.named_registry_value::<mlua::Table>(SYSTEM_PROMPT_FRAGMENTS_REGISTRY)
                else {
                    return false;
                };
                let _ = fragments.raw_set(id, mlua::Value::Nil);
                true
            }))
        },
    )?;

    m.at(Home::State).fn_(
        "runs",
        "List observed agents for a parent session. Records expose owner, parent_agent_id, typed status, supported controls, `started_at_ms` and `elapsed_ms` while running and the child transcript session_id. Sessions that a plugin started are not among them.",
        &["parent_id"],
        |lua, parent_id: String| -> LuaResult<mlua::Value> {
            let records = crate::host::try_with_session_core(|core| {
                let sessions = core.sessions.clone();
                core.agents.restore(&sessions, &parent_id)?;
                let now = protocol::clock::unix_time_ms(core.clock.as_ref());
                Ok::<_, String>(core.agents.runs(&parent_id).map(|agent| {
                    let mut record = serde_json::to_value(core.agent_view(agent)).expect("agent record serializes");
                    record["session_id"] = serde_json::json!(agent.session.id);
                    let started = agent.started_at_ms.filter(|_| core.agent_runs(agent));
                    record["started_at_ms"] = serde_json::json!(started);
                    record["elapsed_ms"] = serde_json::json!(started.map(|at| now.saturating_sub(at)));
                    record["persistence_error"] = serde_json::json!(core.agents.archive_error(&parent_id, &agent.info.id));
                    record
                }).collect::<Vec<_>>())
            }).unwrap_or_else(|| Ok(Vec::new())).map_err(LuaError::external)?;
            crate::lua::serde_to_lua(lua, &records)
        },
    )?;
    let summaries = Arc::downgrade(shared);
    m.at(Home::State).fn_(
        "recent_calls",
        "Return the last `limit` tool calls of a running agent, oldest first, as `{ name, summary }` records. `agent` is the `session_id` of its run, or the ID of the tool call that launched it. `summary` is the first line of what the call does, as plain text. Returns nil when no such agent runs.",
        &["agent", "limit"],
        move |lua, (agent, limit): (String, usize)| -> LuaResult<Option<Vec<mlua::Table>>> {
            let calls = crate::host::try_with_session_core(|core| {
                core.agents.running(&agent).map(|agent| agent.recent_calls(limit))
            })
            .flatten();
            let (Some(calls), Some(shared)) = (calls, summaries.upgrade()) else {
                return Ok(None);
            };
            calls
                .into_iter()
                .map(|(name, args)| {
                    let summary = crate::lua::tool_summary(lua, &shared, &name, &args, true);
                    let call = lua.create_table()?;
                    call.set("name", name)?;
                    call.set("summary", summary.title_text().lines().next().unwrap_or_default())?;
                    Ok(call)
                })
                .collect::<LuaResult<Vec<_>>>()
                .map(Some)
        },
    )?;
    m.at(Home::Change).live_only_fn(
        "stop",
        "Request cancellation from an observed agent's execution owner. `runs` shows the agent cancelled at once; it runs again, with an error notification, when the owner refuses or does not answer. Returns false for unknown, terminal or unsupported agents; never interrupts the parent as a fallback.",
        &["parent_id", "id"],
        |_, (parent_id, id): (String, String)| -> LuaResult<bool> {
            Ok(crate::host::try_with_session_core(|core| core.stop_agent(&parent_id, &id)).unwrap_or(false))
        },
    )?;
    Ok(())
}

pub fn system_prompt_fragments(lua: &Lua) -> Vec<String> {
    let Ok(fragments) = lua.named_registry_value::<mlua::Table>(SYSTEM_PROMPT_FRAGMENTS_REGISTRY)
    else {
        return Vec::new();
    };
    let mut keyed = Vec::new();
    for (id, text) in fragments.pairs::<usize, String>().flatten() {
        if !text.trim().is_empty() {
            keyed.push((id, text));
        }
    }
    keyed.sort_by_key(|(id, _)| *id);
    keyed.into_iter().map(|(_, text)| text).collect()
}
