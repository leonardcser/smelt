//! `smelt.state` - per-plugin state. `smelt.state.get(name)` lives in
//! bundled Lua, and the host carries its tables across reloads
//! ([`crate::lua::carried_state`]). `smelt.state.persistent(name)` is a
//! [`JsonStore`] every smelt process shares.

use crate::json_store::JsonStore;
use crate::lua::doc::{require_live, Tier};
use crate::lua::module::LuaMod;
use crate::lua::value;
use mlua::prelude::*;
use std::path::Path;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, state_root: &Path) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "state",
        "Per-plugin state. `smelt.state.get(name)` returns a table of plain data private to this process, which survives `/reload` but not restart. `smelt.state.persistent(name)` returns a store on disk that survives restarts and that every running smelt shares.",
        Tier::Host,
    )?;
    let dir = state_root.join("plugins");
    let open = move |name: &str| JsonStore::new(dir.join(format!("{name}.json")));
    let store = open.clone();
    m.private_fn(
        "__all",
        &["name"],
        move |lua, name: String| -> LuaResult<mlua::Value> {
            let data = store(&name).read().map_err(LuaError::external)?;
            value::from_json(lua, &data.into())
        },
    )?;
    let store = open.clone();
    // The value of a key, with the encoded form `__replace` compares against.
    m.private_fn(
        "__get",
        &["name", "key"],
        move |lua, (name, key): (String, String)| -> LuaResult<(mlua::Value, Option<String>)> {
            let data = store(&name).read().map_err(LuaError::external)?;
            match data.get(&key) {
                Some(json) => Ok((value::from_json(lua, json)?, Some(json.to_string()))),
                None => Ok((mlua::Value::Nil, None)),
            }
        },
    )?;
    let store = open.clone();
    m.private_fn(
        "__location",
        &["name"],
        move |_, name: String| -> LuaResult<(String, String)> {
            let store = store(&name);
            let (dir, file) = store.location().map_err(LuaError::external)?;
            Ok((
                dir.to_string_lossy().into_owned(),
                file.to_string_lossy().into_owned(),
            ))
        },
    )?;
    m.private_fn(
        "__replace",
        &["name", "key", "expected", "value"],
        move |lua,
              (name, key, expected, value): (String, String, Option<String>, mlua::Value)|
              -> LuaResult<bool> {
            require_live(lua, "writing smelt.state.persistent")?;
            let json = match value {
                mlua::Value::Nil => None,
                value => Some(value::to_json(lua, &value)?),
            };
            open(&name)
                .replace(&key, expected.as_deref(), json)
                .map_err(LuaError::external)
        },
    )
}
