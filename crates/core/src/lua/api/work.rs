//! `smelt.work`: tokens for work outside a turn, which the `work_*` signals
//! and the indicator of the prompt show.

use crate::host::{try_with_core, try_with_session_elsewhere, with_core};
use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "work",
        "Push background work-state tokens. Tokens drive the prompt \
top-bar indicator and the reactive `work_*` signals; plugins observe \
state by subscribing to those signals.",
        Tier::Host,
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
            with_core(|core| {
                let token = core.busy.push_lua_token(label);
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
            let here = try_with_core(|core| core.busy.is_busy()).unwrap_or_default();
            Ok(here || try_with_session_elsewhere(|session| session.is_busy).unwrap_or_default())
        },
    )?;
    Ok(())
}
