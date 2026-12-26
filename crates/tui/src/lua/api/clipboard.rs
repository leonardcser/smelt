//! `smelt.clipboard` - read/write the system clipboard.

use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "clipboard",
        "Read and write the clipboard of the terminal.",
        Tier::UiHost,
    )?;
    m.live_only_fn(
        "write",
        "Write `text` to the system clipboard. Raises if that fails.",
        &["text"],
        |_, text: String| -> LuaResult<()> {
            crate::lua::with_app(|app| app.clipboard.write(&text))?.map_err(LuaError::RuntimeError)
        },
    )?;
    m.live_only_fn(
        "read",
        "Read the current clipboard contents as a string, or `nil` if empty/unavailable.",
        &[],
        |_, ()| Ok(crate::lua::try_with_app(|app| app.clipboard.read()).flatten()),
    )?;
    Ok(())
}
