//! Public names that only a terminal UI provides. Without one they still
//! exist, so one config fits every part of smelt: they do nothing while the
//! config or a module loads, and raise a clear error later.

use std::sync::atomic::{AtomicUsize, Ordering};

use mlua::prelude::*;

/// One path per line, a function's ending in `()`. Written by
/// `cargo xtask gen-lua-docs` from what a session's runtime lacks.
const API: &str = include_str!("ui_only_api.txt");

/// How many modules are being loaded, one inside the other.
struct Loading(AtomicUsize);

/// Has `require` count the modules that load, as one may be required for the
/// first time long after the config loaded.
fn count_loading_modules(lua: &Lua) -> LuaResult<()> {
    lua.set_app_data(Loading(AtomicUsize::new(0)));
    let require: LuaFunction = lua.globals().raw_get("require")?;
    lua.globals().raw_set(
        "require",
        lua.create_function(move |lua, name: LuaValue| {
            let count = |change: fn(&AtomicUsize, usize, Ordering) -> usize| {
                if let Some(loading) = lua.app_data_ref::<Loading>() {
                    change(&loading.0, 1, Ordering::Relaxed);
                }
            };
            count(AtomicUsize::fetch_add);
            let module = require.call::<LuaMultiValue>(name);
            count(AtomicUsize::fetch_sub);
            module
        })?,
    )
}

fn is_loading(lua: &Lua) -> bool {
    !super::doc::is_live(lua)
        || lua
            .app_data_ref::<Loading>()
            .is_some_and(|loading| loading.0.load(Ordering::Relaxed) > 0)
}

/// What `path` answers while code loads.
fn answer(lua: &Lua, path: &str) -> LuaResult<LuaTable> {
    if !is_loading(lua) {
        return Err(super::doc::ui_host_error(path));
    }
    value(lua, path.to_owned())
}

fn function(lua: &Lua, path: String) -> LuaResult<LuaFunction> {
    lua.create_function(move |lua, _: LuaMultiValue| answer(lua, &path))
}

/// Answers for the fields that a table lacks.
fn missing_fields(lua: &Lua, path: String) -> LuaResult<LuaFunction> {
    lua.create_function(move |lua, (_, key): (LuaTable, LuaValue)| {
        let field = key
            .as_string()
            .map(|key| format!("{path}.{}", key.to_string_lossy()));
        let answer = answer(lua, field.as_deref().unwrap_or(&path))?;
        Ok((!key.is_integer()).then_some(answer))
    })
}

/// Stands in for an object such as `smelt.statusline`, and for whatever a
/// function would return. Every use of it gives another one, but as a list it
/// is empty.
fn value(lua: &Lua, path: String) -> LuaResult<LuaTable> {
    let meta = lua.create_table()?;
    meta.raw_set("__call", function(lua, path.clone())?)?;
    meta.raw_set("__index", missing_fields(lua, path.clone())?)?;
    meta.raw_set(
        "__newindex",
        lua.create_function(move |lua, _: LuaMultiValue| answer(lua, &path).map(drop))?,
    )?;
    let value = lua.create_table()?;
    value.set_metatable(Some(meta))?;
    Ok(value)
}

/// Fill the UI-only names this runtime lacks, those of bundled code too.
pub(super) fn install(lua: &Lua) -> LuaResult<()> {
    count_loading_modules(lua)?;
    let internal = lua.create_table()?;
    internal.raw_set("__index", missing_fields(lua, "internal".into())?)?;
    super::module::internal_api_root(lua)?.set_metatable(Some(internal))?;
    let smelt: LuaTable = lua.globals().get("smelt")?;
    for line in API.lines() {
        let (path, is_function) = match line.strip_suffix("()") {
            Some(path) => (path, true),
            None => (line, false),
        };
        let mut names = path.split('.').skip(1).peekable();
        let mut table = smelt.clone();
        while let Some(name) = names.next() {
            let existing: LuaValue = table.raw_get(name)?;
            if names.peek().is_none() {
                if existing.is_nil() && is_function {
                    table.raw_set(name, function(lua, path.to_owned())?)?;
                } else if existing.is_nil() {
                    table.raw_set(name, value(lua, path.to_owned())?)?;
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
