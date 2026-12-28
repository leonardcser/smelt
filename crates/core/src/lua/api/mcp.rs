//! `smelt.mcp` - config-time MCP server registration. Unknown fields and types raise errors.

use crate::lua::doc::{Home, Tier};
use crate::lua::lua_type::{LuaType, LuaTypeTuple};
use crate::lua::module::LuaMod;
use crate::lua::shared::lock;
use crate::lua::LuaShared;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_mcp::{McpServerConfig, McpStatus, McpToolDef, McpTransportConfig};
use std::sync::Arc;

fn status_to_table(lua: &Lua, status: &McpStatus) -> LuaResult<mlua::Table> {
    let t = lua.create_table()?;
    t.set("kind", status.as_str())?;
    match status {
        McpStatus::Connected { since_ms } => {
            t.set("since_ms", *since_ms)?;
        }
        McpStatus::Error { message, at_ms } => {
            t.set("error", message.as_str())?;
            t.set("at_ms", *at_ms)?;
        }
        _ => {}
    }
    Ok(t)
}

fn config_to_table(lua: &Lua, config: &McpServerConfig) -> LuaResult<mlua::Table> {
    let t = lua.create_table()?;
    t.set("description", config.description.as_str())?;
    t.set("enabled", config.enabled)?;
    t.set("timeout_ms", config.timeout)?;
    match &config.transport {
        McpTransportConfig::Local { command, env } => {
            t.set("type", "local")?;
            let cmd_tbl = lua.create_table()?;
            for (i, arg) in command.iter().enumerate() {
                cmd_tbl.set(i + 1, arg.as_str())?;
            }
            t.set("command", cmd_tbl)?;
            let env_tbl = lua.create_table()?;
            for (k, v) in env {
                env_tbl.set(k.as_str(), v.as_str())?;
            }
            t.set("env", env_tbl)?;
        }
        McpTransportConfig::Http { url, headers } => {
            t.set("type", "http")?;
            t.set("url", url.as_str())?;
            let headers_tbl = lua.create_table()?;
            for (name, value) in headers {
                headers_tbl.set(name.as_str(), value.as_str())?;
            }
            t.set("headers", headers_tbl)?;
        }
    }
    Ok(t)
}

fn tool_to_table(lua: &Lua, def: &McpToolDef) -> LuaResult<mlua::Table> {
    let row = lua.create_table()?;
    row.set("server", def.server_name.as_str())?;
    row.set("name", def.tool_name.as_str())?;
    row.set("qualified_name", def.qualified_name())?;
    row.set("description", def.description.as_str())?;
    if let Ok(s) = serde_json::to_string(&def.input_schema) {
        row.set("schema", s)?;
    }
    Ok(row)
}

/// Wrapper that accepts either a single command string or a list of
/// argv strings. The first element is the executable; remaining
/// elements are prepended to `args`.
#[derive(Debug, Default)]
pub struct LuaCommand(pub Vec<String>);

impl FromLua for LuaCommand {
    fn from_lua(value: mlua::Value, _: &Lua) -> LuaResult<Self> {
        match value {
            mlua::Value::Nil => Ok(Self(Vec::new())),
            mlua::Value::String(s) => Ok(Self(vec![s.to_string_lossy().to_string()])),
            mlua::Value::Table(t) => {
                let mut out = Vec::new();
                for i in 1..=t.raw_len() {
                    out.push(t.get(i)?);
                }
                Ok(Self(out))
            }
            other => Err(mlua::Error::external(format!(
                "expected string or list, got {}",
                other.type_name()
            ))),
        }
    }
}

impl LuaType for LuaCommand {
    fn lua_type() -> String {
        "string|string[]".into()
    }
}

impl LuaTypeTuple for LuaCommand {
    const ARITY: usize = 1;
    fn lua_param_list(param_names: &[&'static str]) -> String {
        let name = param_names.first().copied().unwrap_or("arg1");
        format!("{}: {}", name, <Self as LuaType>::lua_type())
    }
}

/// MCP server config accepted by `smelt.mcp.register`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.mcp.Config")]
pub struct LuaMcpConfig {
    /// Server kind: `"http"` with `url`, `"local"` with `command`. Defaults to the one whose field is set.
    #[lua(rename = "type")]
    pub kind: Option<String>,
    /// Executable + leading argv. Either a string (`"my-server"`) or a list (`{"my-server", "--flag"}`).
    #[lua(default)]
    pub command: LuaCommand,
    /// Trailing arguments appended after `command`.
    #[lua(default)]
    pub args: Vec<String>,
    /// Address of a server reached over Streamable HTTP.
    pub url: Option<String>,
    /// HTTP headers sent with every request to `url`, such as `Authorization`.
    #[lua(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// Human-readable description shown by `/mcp`.
    pub description: Option<String>,
    /// Extra environment variables to set on the child process.
    #[lua(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Request timeout in milliseconds. Defaults to `30000`.
    pub timeout_ms: Option<u64>,
    /// Whether the server is enabled. Defaults to `true`.
    pub enabled: Option<bool>,
}

impl LuaMcpConfig {
    fn transport(self) -> Result<McpTransportConfig, String> {
        let default_kind = if self.url.is_some() { "http" } else { "local" };
        match self.kind.as_deref().unwrap_or(default_kind) {
            "local" => {
                if self.url.is_some() || !self.headers.is_empty() {
                    return Err("`url` and `headers` are only for `http` servers".into());
                }
                let mut command = self.command.0;
                command.extend(self.args);
                Ok(McpTransportConfig::Local {
                    command,
                    env: self.env,
                })
            }
            "http" => {
                if !self.command.0.is_empty() || !self.args.is_empty() || !self.env.is_empty() {
                    return Err("`command`, `args` and `env` are only for `local` servers".into());
                }
                Ok(McpTransportConfig::Http {
                    url: self.url.ok_or("an `http` server needs a `url`")?,
                    headers: self.headers,
                })
            }
            kind => Err(format!("unknown type `{kind}`; use `local` or `http`")),
        }
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "mcp",
        "Config-time MCP server registration. Unknown fields raise errors.",
        Tier::Host,
    )?;
    let shared = Arc::clone(shared);
    m.fn_(
        "register",
        "Declare an MCP server named `name`. See [`smelt.mcp.Config`](mcp.md#smeltmcpconfig). Registering an existing name replaces that server until the returned `Reg` is removed. A running server follows at the next `/reload`, which also retries servers that failed.",
        &["name", "cfg"],
        move |_, (name, cfg): (String, LuaMcpConfig)| -> LuaResult<crate::lua::reg::LuaReg> {
            let config = McpServerConfig {
                description: cfg.description.clone().unwrap_or_default(),
                enabled: cfg.enabled.unwrap_or(true),
                timeout: cfg.timeout_ms.unwrap_or(30000),
                transport: cfg.transport().map_err(|error| {
                    mlua::Error::external(format!("smelt.mcp.register: {name}: {error}"))
                })?,
            };
            let token = lock(&shared.mcp_configs).register(&name, config);
            let shared = Arc::clone(&shared);
            Ok(crate::lua::reg::LuaReg::new(move || {
                lock(&shared.mcp_configs).remove(&name, token)
            }))
        },
    )?;

    m.at(Home::Session).fn_(
        "list",
        "Snapshot every declared MCP server. Each row is `{ name, description, server_info, config, status, tool_count, tools, skipped_tools }` where `description` is the configured human summary, `server_info` is `{ name, version, instructions }?`, `status` is `{ kind = \"disabled\"|\"connecting\"|\"connected\"|\"error\", since_ms?, error?, at_ms? }`, `tools` contains `{ server, name, qualified_name, description, schema }` rows, and `skipped_tools` contains `{ name, reason }` rows for tools smelt cannot offer to a model.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            let rows = crate::host::try_with_session_core(|core| -> LuaResult<Vec<mlua::Table>> {
                let Some(ref mgr) = core.mcp else {
                    return Ok(Vec::new());
                };
                let mut rows = Vec::new();
                for server in mgr.servers_snapshot() {
                    let row = lua.create_table()?;
                    row.set("name", server.name.as_str())?;
                    row.set("description", server.description())?;
                    if let Some(info) = server.info() {
                        let info_tbl = lua.create_table()?;
                        info_tbl.set("name", info.name.as_str())?;
                        info_tbl.set("version", info.version.as_str())?;
                        info_tbl.set("instructions", info.instructions.as_str())?;
                        row.set("server_info", info_tbl)?;
                    }
                    row.set("config", config_to_table(lua, &server.config)?)?;
                    row.set("status", status_to_table(lua, &server.status())?)?;
                    let mut tools = server.tools().to_vec();
                    tools.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
                    row.set("tool_count", tools.len())?;
                    let tools_tbl = lua.create_table()?;
                    for (i, def) in tools.iter().enumerate() {
                        tools_tbl.set(i + 1, tool_to_table(lua, def)?)?;
                    }
                    row.set("tools", tools_tbl)?;
                    let skipped_tbl = lua.create_table()?;
                    for tool in server.skipped_tools() {
                        let skipped = lua.create_table()?;
                        skipped.set("name", tool.name.as_str())?;
                        skipped.set("reason", tool.reason.as_str())?;
                        skipped_tbl.push(skipped)?;
                    }
                    row.set("skipped_tools", skipped_tbl)?;
                    rows.push(row);
                }
                rows.sort_by(|a, b| {
                    let an: String = a.get("name").unwrap_or_default();
                    let bn: String = b.get("name").unwrap_or_default();
                    an.cmp(&bn)
                });
                Ok(rows)
            })
            .transpose()?
            .unwrap_or_default();
            for (i, row) in rows.into_iter().enumerate() {
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;
    m.at(Home::Session).fn_(
        "tools",
        "Snapshot every discovered MCP tool. Each row is `{ server, name, qualified_name, description, schema }`. When `server` is provided, only that server's tools are returned; otherwise tools from every connected server.",
        &["server"],
        |lua, server: Option<String>| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            let rows = crate::host::try_with_session_core(|core| -> LuaResult<Vec<mlua::Table>> {
                let Some(ref mgr) = core.mcp else {
                    return Ok(Vec::new());
                };
                let mut rows = Vec::new();
                let defs = match &server {
                    Some(name) => mgr
                        .server(name)
                        .map(|server| server.tools().to_vec())
                        .unwrap_or_default(),
                    None => mgr.tool_defs(),
                };
                for def in defs {
                    rows.push(tool_to_table(lua, &def)?);
                }
                Ok(rows)
            })
            .transpose()?
            .unwrap_or_default();
            for (i, row) in rows.into_iter().enumerate() {
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;
    m.at(Home::State).fn_(
        "status",
        "Return the lifecycle status for server `name`: `\"disabled\"`, `\"connecting\"`, `\"connected\"`, or `\"error\"`. Returns `nil` when no server with that name is declared. Without a name, return the status of every server by name. Safe to call from a status renderer or keymap.",
        &["name"],
        |lua, name: Option<String>| -> LuaResult<mlua::Value> {
            let servers = crate::host::try_with_session_core(|core| core.mcp.clone()).flatten();
            let status = |server: &smelt_mcp::McpServer| server.status().as_str();
            match name {
                Some(name) => servers.and_then(|mgr| mgr.server(&name).map(|s| status(&s))).into_lua(lua),
                None => {
                    let servers = servers.map(|mgr| mgr.servers_snapshot()).unwrap_or_default();
                    let all = servers.iter().map(|s| (s.name.as_str(), status(s)));
                    lua.create_table_from(all)?.into_lua(lua)
                }
            }
        },
    )?;

    Ok(())
}
