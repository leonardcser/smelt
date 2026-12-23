//! Public names that only a terminal UI provides. Without one they still
//! exist and raise a clear error, so a config meets the same namespace in
//! every frontend and guards UI setup with `smelt.frontend.is_interactive()`.

use mlua::prelude::*;

/// One path per line, a function's ending in `()`. Written by
/// `cargo xtask gen-lua-docs` from what a headless runtime lacks.
const API: &str = include_str!("ui_only_api.txt");

fn raising(lua: &Lua, path: &'static str) -> LuaResult<LuaFunction> {
    lua.create_function(move |_, _: LuaMultiValue| Err::<(), _>(super::doc::ui_host_error(path)))
}

/// A stand-in for an object such as `smelt.statusline`: any use of it raises.
fn raising_value(lua: &Lua, path: &'static str) -> LuaResult<LuaTable> {
    let raise = raising(lua, path)?;
    let meta = lua.create_table()?;
    for event in ["__index", "__newindex", "__call"] {
        meta.raw_set(event, raise.clone())?;
    }
    let value = lua.create_table()?;
    value.set_metatable(Some(meta))?;
    Ok(value)
}

/// Fill the UI-only names this runtime lacks.
pub(super) fn install(lua: &Lua) -> LuaResult<()> {
    let smelt: LuaTable = lua.globals().get("smelt")?;
    for line in API.lines() {
        let (path, function) = match line.strip_suffix("()") {
            Some(path) => (path, true),
            None => (line, false),
        };
        let mut names = path.split('.').skip(1).peekable();
        let mut table = smelt.clone();
        while let Some(name) = names.next() {
            let existing: LuaValue = table.raw_get(name)?;
            if names.peek().is_none() {
                if existing.is_nil() && function {
                    table.raw_set(name, raising(lua, path)?)?;
                } else if existing.is_nil() {
                    table.raw_set(name, raising_value(lua, path)?)?;
                }
                break;
            }
            table = match existing {
                LuaValue::Table(child) => child,
                LuaValue::Nil => {
                    let child = lua.create_table()?;
                    table.raw_set(name, child.clone())?;
                    child
                }
                _ => break,
            };
        }
    }
    Ok(())
}
