//! `smelt.rpc` - JSON-RPC with child processes. Its functions live in the
//! bundled `bootstrap/rpc.lua` chunk.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "rpc",
        "JSON-RPC 2.0 with a child process over its stdin and stdout, each message framed with a `Content-Length` header as in LSP, for language servers and other stdio servers.",
        Tier::Host,
    )?;
    crate::lua::module::internal_api_table(lua, "smelt.rpc")?.raw_set("null", mlua::Value::NULL)?;
    m.private_fn("decoder", &[], |lua, ()| {
        let mut decoder = crate::rpc_frame::Decoder::default();
        lua.create_function_mut(move |lua, chunk: mlua::LuaString| {
            let bytes = chunk.as_bytes();
            let mut input = bytes.as_ref();
            let messages = lua.create_table()?;
            while let Some(message) = decoder.read(&mut input).map_err(mlua::Error::runtime)? {
                if !message.is_object() {
                    return Err(mlua::Error::runtime("expected an RPC message"));
                }
                messages.raw_push(crate::lua::value::from_json_preserving_nulls(
                    lua, &message,
                )?)?;
            }
            Ok(messages)
        })
    })?;
    Ok(())
}
