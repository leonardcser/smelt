//! `smelt.lsp` - generic stdio LSP client used by the optional LSP plugin.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::value;
use crate::lua::{LuaJson, LuaShared};
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "lsp",
        "Generic stdio Language Server Protocol client. Used by the optional LSP tool plugin.",
        Tier::Host,
    )?;

    register_call(&m, shared)?;

    {
        let s = shared.clone();
        m.fn_(
            "configure",
            "Configure available language servers. `servers` maps names to `{ cmd, language_id, extensions, root_markers }`.",
            &["config"],
            move |lua, config: mlua::Table| -> LuaResult<()> {
                let config_json = value::table_to_json(lua, &config)?;
                let config = serde_json::from_value::<crate::lsp::LspConfig>(config_json)
                    .map_err(mlua::Error::external)?;
                *s.lsp_config
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = config;
                Ok(())
            },
        )?;
    }
    Ok(())
}

fn register_call(m: &LuaMod, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let s = shared.clone();
    m.private_live_only_fn(
        "__call",
        &["operation", "args"],
        move |lua, (operation, args): (String, mlua::Table)| -> LuaResult<u64> {
            let args = value::table_to_json(lua, &args)?;
            let manager = s.session.lsp.clone();
            Ok(s.start(async move { LuaJson::new(manager.call(&operation, args).await?) }))
        },
    )
}
