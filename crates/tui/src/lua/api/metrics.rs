//! `smelt.metrics` - usage ledger access.

use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "metrics",
        "Usage ledger access. UiHost-only.",
        Tier::UiHost,
    )?;
    m.fn_(
        "entries",
        "Return entries from the usage ledger. Recent entries are single calls; entries older than yesterday are per-day, per-model totals whose `calls` field counts the calls they summarize. Lua commands aggregate and render these records into UI.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let entries = crate::lua::try_with_platform_host(|host| host.usage_entries())
                .unwrap_or_default();
            let out = lua.create_table()?;
            for (i, e) in entries.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("timestamp_ms", e.timestamp_ms)?;
                row.set("calls", e.calls)?;
                row.set("prompt_tokens", e.prompt_tokens)?;
                row.set("completion_tokens", e.completion_tokens)?;
                row.set("model", e.model.as_str())?;
                row.set("cost_usd", e.cost_usd)?;
                row.set("cache_read_tokens", e.cache_read_tokens)?;
                row.set("cache_write_tokens", e.cache_write_tokens)?;
                row.set("reasoning_tokens", e.reasoning_tokens)?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;

    Ok(())
}
