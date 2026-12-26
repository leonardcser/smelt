//! The Lua API that a session and a UI share.

pub(crate) mod agent;
mod auth;
mod build;
mod builtins;
pub(crate) mod cli;
mod cmd;
mod delivery;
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
mod part;
mod path;
mod perf;
pub(crate) mod permissions;
mod phase;
mod process;
mod provider;
mod question;
pub mod reasoning;
pub mod references;
mod reg;
mod remote;
mod rpc;
pub(crate) mod sandbox;
mod session;
mod sessions;
mod settings;
mod shell;
mod signal;
mod skills;
mod spawn;
mod sqlite;
mod start;
mod state;
mod task;
pub mod text;
mod time;
mod timer;
pub use timer::set_timer;
mod model;
pub(crate) mod tools;
mod transcript;
mod transcript_groups;
mod trust;
mod work;
mod workspace;

use crate::lua::doc::{record_module_doc, ApiVisibility};
use mlua::prelude::*;
use std::sync::Arc;

/// Register all Host-tier namespaces on the `smelt` table.
pub fn register_host_api(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<crate::lua::LuaShared>,
    paths: &super::runtime::LuaLoadPaths,
) -> LuaResult<()> {
    let state_root = &paths.state_root;
    let cache_root = &paths.cache_root;
    crate::lua::option_class::register(lua, &crate::lua::module::internal_api_root(lua)?)?;
    crate::lua::reg::register_class_doc();
    record_module_doc(
        "smelt",
        "Functions of `smelt` itself, such as reloading, restarting and spawning tasks.",
        ApiVisibility::Public,
    );
    build::register(lua, smelt)?;
    part::register(lua, smelt)?;
    agent::register(lua, smelt, shared)?;
    engine::register(lua, smelt, shared)?;
    session::register(lua, smelt)?;
    sessions::register(lua, smelt, shared)?;
    auth::register(lua, smelt, shared)?;
    builtins::register(lua, smelt, shared)?;
    time::register(lua, smelt, shared)?;
    cli::register(lua, smelt, shared)?;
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
    work::register(lua, smelt)?;
    workspace::register(lua, smelt)?;
    model::register(lua, smelt)?;
    // After `permissions`: modes use its `Access` type.
    mode::register(lua, smelt, shared)?;
    phase::register(lua, smelt, shared)?;
    process::register(lua, smelt, shared)?;
    provider::register(lua, smelt, shared)?;
    question::register(lua, smelt)?;
    remote::register(lua, shared)?;
    shell::register(lua, smelt)?;
    signal::register(lua, smelt, shared)?;
    skills::register(lua, smelt, shared)?;
    spawn::register(lua, smelt, shared)?;
    sqlite::register(lua, smelt, shared, state_root)?;
    state::register(lua, smelt, state_root)?;
    task::register(lua, smelt, shared)?;
    settings::register(lua, smelt, shared)?;
    text::register(lua, smelt)?;
    references::register(lua, smelt)?;
    timer::register(lua, smelt, shared)?;
    tools::register(lua, smelt, shared)?;
    transcript::register(lua, smelt, shared)?;
    trust::register(lua, smelt, shared, state_root)?;
    Ok(())
}
