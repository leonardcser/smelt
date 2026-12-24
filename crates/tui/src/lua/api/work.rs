//! `smelt.work` - push background work-state tokens. This module is the
//! engine/state-machine surface: tokens here drive the reactive `work_*`
//! signals and the prompt top-bar indicator. UiHost-only.

use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::reg::LuaReg;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "work",
        "Push background work-state tokens. Tokens drive the prompt \
top-bar indicator and the reactive `work_*` signals; plugins observe \
state by subscribing to those signals.",
        Tier::UiHost,
    )?;
    m.live_only_fn(
        "busy",
        "Push a busy token onto the per-app stack and return a `Reg` \
whose `:remove()` pops it. While any token is live the prompt top-bar \
indicator animates with the top token's `label`, and `work_state` \
flips to `\"busy\"` (unless an engine-side turn is also live, in \
which case engine state wins). Multiple plugins can hold tokens \
concurrently; the most recently pushed label wins for display.",
        &["label"],
        |_, label: String| -> LuaResult<LuaReg> {
            crate::lua::with_app(|app| {
                let token = app.busy_stack.push_lua_token(label);
                LuaReg::new(move || token.release())
            })
        },
    )?;
    m.declaration_fn(
        "is_busy",
        "Return `true` while at least one `smelt.work.busy` token is \
live. Plugins that need richer state (top label, full stack, retry \
countdown, archived outcome) subscribe to the reactive `work_*` signals \
instead.",
        &[],
        |_, ()| {
            Ok(
                crate::lua::try_with_app(|app| app.busy_stack.is_busy() || app.session_is_busy())
                    .unwrap_or(false),
            )
        },
    )?;
    Ok(())
}
