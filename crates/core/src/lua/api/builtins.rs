//! `smelt.builtins` - opt out of bundled `smelt.<dotted>` modules before
//! they are auto-loaded. Designed to be called from `early.lua` so the
//! `require()` for a disabled module is skipped entirely. Calls made
//! later still mark the module as disabled, but the module body has
//! already executed by then. For post-hoc removal, hold the `Reg`
//! returned by `smelt.tools.register` or `smelt.cmd.register` and call
//! `:remove()`.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::shared::lock;
use crate::lua::LuaShared;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::sync::Arc;

/// Selector accepted by `smelt.builtins.disable`. Each list
/// is a set of bundled module short-names - see the table below for the
/// `smelt.<dotted>` form each one expands to.
///
/// | field | expansion |
/// |---|---|
/// | `tools = { "web_search" }` | `smelt.tools.web_search` |
/// | `commands = { "compact" }` | `smelt.commands.compact` |
/// | `plugins = { "predict" }` | `smelt.plugins.predict` |
/// | `dialogs = { "resume" }` | `smelt.dialogs.resume` |
/// | `modules = { "smelt.foo.bar" }` | passed through verbatim |
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.builtins.Selector")]
pub struct LuaBuiltinsSelector {
    /// Short tool names under `smelt.tools.*` (e.g. `"bash"`, `"web_search"`).
    #[lua(default)]
    pub tools: Vec<String>,
    /// Short command names under `smelt.commands.*` (e.g. `"compact"`).
    #[lua(default)]
    pub commands: Vec<String>,
    /// Short plugin names under `smelt.plugins.*` (e.g. `"predict"`).
    #[lua(default)]
    pub plugins: Vec<String>,
    /// Short dialog names under `smelt.dialogs.*` (e.g. `"resume"`).
    #[lua(default)]
    pub dialogs: Vec<String>,
    /// Fully-qualified `smelt.<dotted>` module names, passed through verbatim.
    #[lua(default)]
    pub modules: Vec<String>,
}

fn expand(sel: &LuaBuiltinsSelector) -> Vec<String> {
    let mut out = Vec::new();
    for name in &sel.tools {
        out.push(format!("smelt.tools.{name}"));
    }
    for name in &sel.commands {
        out.push(format!("smelt.commands.{name}"));
    }
    for name in &sel.plugins {
        out.push(format!("smelt.plugins.{name}"));
    }
    for name in &sel.dialogs {
        out.push(format!("smelt.dialogs.{name}"));
    }
    for module in &sel.modules {
        out.push(module.clone());
    }
    out
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "builtins",
        "Opt out of bundled `smelt.<dotted>` modules. Call from \
`early.lua` to prevent the module from auto-loading; calls made later \
mark the module as disabled but its body has already run. For runtime \
removal, hold the `Reg` returned by `smelt.tools.register` or \
`smelt.cmd.register` and call `:remove()`.",
        Tier::Host,
    )?;

    {
        let s = shared.clone();
        m.fn_(
            "disable",
            "Mark the bundled modules in `selector` as disabled. The auto-loader skips matching `require()` calls. Call from `early.lua` for full effect.",
            &["selector"],
            move |_, sel: LuaBuiltinsSelector| -> LuaResult<()> {
                lock(&s.disabled_modules).extend(expand(&sel));
                Ok(())
            },
        )?;
    }

    Ok(())
}
