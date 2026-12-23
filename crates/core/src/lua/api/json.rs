//! `smelt.json` - JSON encode/decode helpers for Lua plugins.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::value;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;

/// Options for `smelt.json.encode`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.json.EncodeOpts")]
struct LuaEncodeOpts {
    /// Format with indentation.
    #[lua(default)]
    pretty: bool,
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "json",
        "Encode/decode JSON for Lua plugins. Tables with contiguous 1..N integer keys encode as arrays; other tables encode as objects. Use `smelt.json.array()` when an empty table must encode as an array.",
        Tier::Host,
    )?;

    m.fn_(
        "array",
        "Create an empty JSON array table. Unlike `{}`, it encodes as `[]` while empty.",
        &[],
        |lua, ()| value::new_array(lua),
    )?;

    m.value(
        "null",
        "JSON `null`, for places where nil would leave no trace: an array item, or an object field that must be sent as `null`. `smelt.json.decode` returns it for null array items; null object fields are absent.",
        "lightuserdata",
        LuaValue::NULL,
    )?;

    m.fn_(
        "encode",
        "Encode a Lua value as JSON. Tables with contiguous 1..N integer keys encode as arrays; other tables encode as objects. Use `smelt.json.array()` for an empty array. Raises an error for cycles, nesting deeper than 128 levels, functions and other non-data values, non-finite numbers, and strings that are not valid UTF-8.",
        &["value", "opts"],
        |lua, (input, opts): (mlua::Value, Option<LuaEncodeOpts>)| -> LuaResult<String> {
            let json = value::to_json(lua, &input)?;
            if opts.is_some_and(|opts| opts.pretty) {
                serde_json::to_string_pretty(&json).map_err(mlua::Error::external)
            } else {
                serde_json::to_string(&json).map_err(mlua::Error::external)
            }
        },
    )?;

    m.fn_(
        "decode",
        "Decode JSON into a Lua value. Returns nil and an error message when `text` is not valid JSON. Null object fields are absent; null array items are `smelt.json.null`.",
        &["text"],
        |lua, text: String| -> LuaResult<(mlua::Value, Option<String>)> {
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(json) => Ok((value::from_json(lua, &json)?, None)),
                Err(err) => Ok((mlua::Value::Nil, Some(err.to_string()))),
            }
        },
    )?;

    Ok(())
}
