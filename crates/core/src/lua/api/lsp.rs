//! `smelt.lsp` - generic stdio LSP client used by the optional LSP plugin.

use crate::lsp::{LspConfig, LspServerConfig};
use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::shared::lock;
use crate::lua::value;
use crate::lua::{LuaJson, LuaShared};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;

/// Options of `smelt.lsp.configure`.
#[derive(LuaOpts)]
#[lua(name = "smelt.lsp.Config")]
struct Config {
    /// Language servers by name.
    servers: Option<HashMap<String, ServerConfig>>,
}

/// How to start a language server and which files it serves.
#[derive(LuaOpts)]
#[lua(name = "smelt.lsp.ServerConfig")]
struct ServerConfig {
    /// Command and arguments of the server.
    cmd: Vec<String>,
    /// File extensions it serves, without the dot.
    extensions: Option<Vec<String>>,
    /// LSP language id sent for opened documents.
    language_id: Option<String>,
    /// Files or directories searched upward to find the project root.
    root_markers: Option<Vec<String>>,
    /// Time the server has to answer the initialize request.
    init_timeout_ms: Option<u64>,
    /// Time the server has to answer any other request.
    request_timeout_ms: Option<u64>,
    /// How long the first request waits for the server to start.
    startup_wait_ms: Option<u64>,
    /// JSON value sent in the initialize request.
    initialization_options: Option<mlua::Value>,
    /// JSON value sent as the workspace configuration.
    settings: Option<mlua::Value>,
}

impl ServerConfig {
    fn into_config(self, lua: &Lua) -> LuaResult<LspServerConfig> {
        let json = |value: Option<mlua::Value>| match value {
            Some(value) => value::to_json(lua, &value),
            None => Ok(serde_json::Value::Null),
        };
        let defaults = LspServerConfig::new(self.cmd);
        Ok(LspServerConfig {
            extensions: self.extensions.unwrap_or_default(),
            language_id: self.language_id,
            root_markers: self.root_markers.unwrap_or_default(),
            init_timeout_ms: self.init_timeout_ms.unwrap_or(defaults.init_timeout_ms),
            request_timeout_ms: self
                .request_timeout_ms
                .unwrap_or(defaults.request_timeout_ms),
            startup_wait_ms: self.startup_wait_ms.unwrap_or(defaults.startup_wait_ms),
            initialization_options: json(self.initialization_options)?,
            settings: json(self.settings)?,
            ..defaults
        })
    }
}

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
            "Replace the available language servers.",
            &["config"],
            move |lua, config: Config| -> LuaResult<()> {
                let servers = config
                    .servers
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name, server)| Ok((name, server.into_config(lua)?)))
                    .collect::<LuaResult<_>>()?;
                *lock(&s.lsp_config) = LspConfig { servers };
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
            let manager = s.services.lsp.clone();
            Ok(s.start(async move { LuaJson::new(manager.call(&operation, args).await?) }))
        },
    )
}
