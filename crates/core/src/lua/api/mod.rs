//! Host-tier Lua API bindings (TUI and headless).

#[macro_export]
macro_rules! host_read {
    ($lua:expr, |$host:ident| $body:expr) => {{
        $lua.create_function(|_, ()| {
            Ok($crate::host::try_with_core(|$host| $body).unwrap_or_default())
        })?
    }};
}

pub(crate) mod agent;
mod auth;
mod builtins;
pub(crate) mod cli;
mod clipboard;
mod cmd;
mod diff;
pub mod document;
mod engine;
mod events;
mod files;
mod frontend;
mod fs;
mod fuzzy;
mod html;
mod http;
mod image;
#[cfg(unix)]
mod ipc;
mod json;
pub mod layout;
mod log;
mod lsp;
mod mcp;
mod messages;
pub mod mode;
mod notebook;
mod notify;
mod os;
mod path;
mod perf;
pub(crate) mod permissions;
mod phase;
mod process;
mod provider;
pub mod reasoning;
mod reg;
mod rpc;
pub(crate) mod sandbox;
mod session;
mod shell;
mod signal;
mod skills;
mod spawn;
mod sqlite;
mod state;
mod task;
pub mod text;
mod time;
mod timer;
pub use timer::set_timer;
mod tools;
mod transcript;
mod transcript_groups;
mod trust;

use mlua::prelude::*;
use std::sync::Arc;

/// Register all Host-tier namespaces on the `smelt` table.
pub fn register_host_api(
    lua: &Lua,
    smelt: &mlua::Table,
    _smelt_keymap: &mlua::Table,
    shared: &Arc<crate::lua::LuaShared>,
    paths: &super::runtime::LuaLoadPaths,
) -> LuaResult<()> {
    let state_root = &paths.state_root;
    let cache_root = &paths.cache_root;
    crate::lua::reg::register_class_doc();
    agent::register(lua, smelt)?;
    engine::register(lua, smelt, shared)?;
    session::register(lua, smelt)?;
    auth::register(lua, smelt, shared)?;
    builtins::register(lua, smelt, shared)?;
    time::register(lua, smelt, shared)?;
    cli::register(lua, smelt, shared)?;
    clipboard::register(lua, smelt)?;
    cmd::register(lua, smelt, shared)?;
    document::register(lua, smelt, shared)?;
    diff::register(lua, smelt, shared)?;
    events::register(lua, smelt, shared)?;
    files::register(lua, smelt, shared)?;
    frontend::register(lua, smelt, shared)?;
    fs::register(lua, smelt, shared)?;
    fuzzy::register(lua, smelt)?;
    html::register(lua, smelt)?;
    http::register(lua, smelt, shared, cache_root)?;
    image::register(lua, smelt, shared)?;
    #[cfg(unix)]
    ipc::register(lua, smelt, shared)?;
    json::register(lua, smelt)?;
    layout::register(lua, smelt, shared)?;
    log::register(lua, smelt, shared)?;
    lsp::register(lua, smelt, shared)?;
    mcp::register(lua, smelt, shared)?;
    messages::register(lua, smelt, shared)?;
    notebook::register(lua, shared)?;
    notify::register(lua, smelt, shared)?;
    os::register(lua, smelt, shared)?;
    reasoning::register(lua, smelt)?;
    reg::register(lua, smelt)?;
    rpc::register(lua, smelt)?;
    sandbox::register(lua, smelt)?;
    path::register(lua, smelt, shared, paths)?;
    perf::register(lua, smelt)?;
    permissions::register(lua, smelt, shared)?;
    // After `permissions`: modes use its `Access` type.
    mode::register(lua, smelt, shared)?;
    phase::register(lua, smelt, shared)?;
    process::register(lua, smelt, shared)?;
    provider::register(lua, smelt, shared)?;
    shell::register(lua, smelt)?;
    signal::register(lua, smelt, shared)?;
    skills::register(lua, smelt, shared)?;
    spawn::register(lua, smelt, shared)?;
    sqlite::register(lua, smelt, shared, state_root)?;
    state::register(lua, smelt, state_root)?;
    task::register(lua, smelt, shared)?;
    text::register(lua, smelt)?;
    timer::register(lua, smelt, shared)?;
    tools::register(lua, smelt, shared)?;
    transcript::register(lua, smelt, shared)?;
    trust::register(lua, smelt, shared, state_root)?;
    Ok(())
}
