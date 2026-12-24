//! `smelt.frontend` - query which frontend (TUI vs headless) is running.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "frontend",
        "Query whether the frontend can prompt a user (TUI vs headless).",
        Tier::Host,
    )?;
    let session_shared = Arc::clone(shared);
    m.fn_(
        "runs_session",
        "Return `true` when this process runs the session, `false` in a UI that shows a session of another process. Plugins that act for the agent, such as a hook on every turn, belong where the session runs. Valid from the first line of `init.lua`.",
        &[],
        move |_, ()| -> LuaResult<bool> { Ok(session_shared.frontend().runs_session()) },
    )?;
    let ui_shared = Arc::clone(shared);
    m.fn_(
        "shows_ui",
        "Return `true` when this process draws the UI, `false` in a session that UIs of other processes show or that runs headless. Plugins that act for the person in front of the UI, such as a prompt prediction, belong there. Valid from the first line of `init.lua`.",
        &[],
        move |_, ()| -> LuaResult<bool> { Ok(ui_shared.frontend().shows_ui()) },
    )?;
    let machine_shared = Arc::clone(shared);
    m.fn_(
        "on_session_machine",
        "Return `true` when this process runs on the machine where the session works, `false` in a UI that shows a session of another machine. There, `smelt.fs`, `smelt.git` and `smelt.process` act on the machine of the session, and `smelt.here` on this one. Valid from the first line of `init.lua`.",
        &[],
        move |_, ()| -> LuaResult<bool> { Ok(machine_shared.frontend().on_session_machine()) },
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
