//! `smelt.frontend` - query which frontend (TUI vs headless) is running.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "frontend",
        "Query which frontend is active (TUI vs headless).",
        Tier::Host,
    )?;
    let kind_shared = Arc::clone(shared);
    m.fn_(
        "kind",
        "Return the active frontend kind (`\"tui\"` or `\"headless\"`). Valid from the first line of `init.lua`.",
        &[],
        move |_, ()| -> LuaResult<String> { Ok(kind_shared.frontend().as_str().to_string()) },
    )?;

    let interactive_shared = Arc::clone(shared);
    m.fn_(
        "is_interactive",
        "Return `true` when the frontend supports interactive prompts (a TTY user is present). Valid from the first line of `init.lua`.",
        &[],
        move |_, ()| -> LuaResult<bool> { Ok(interactive_shared.frontend().is_interactive()) },
    )?;

    Ok(())
}
