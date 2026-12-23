//! `smelt.phase` - query the current boot phase.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let shared = shared.clone();
    LuaMod::extend(lua, smelt.clone(), "smelt", Tier::Host).fn_(
        "phase",
        "Return the boot phase: `\"early\"` while `early.lua` runs, `\"init\"` while plugins and `init.lua` load, then `\"running\"`. Use it to branch or to check that a call comes early enough.",
        &[],
        move |_, ()| -> LuaResult<&'static str> { Ok(shared.phase().as_str()) },
    )
}
