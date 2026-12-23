use crate::host::{try_with_core, try_with_session, SessionChange};
use crate::lua::{doc::Tier, module::LuaMod};
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(lua, smelt, "model", "Model selector. `smelt.signal.get(\"model\")` reads the active model key, `smelt.model.set(v)` switches, and `smelt.model.list()` returns the available models.", Tier::Host)?;
    m.fn_(
        "fast",
        "Return `{ supported, active }`: whether the active model supports accelerated inference, and whether it is on for this session.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let supported = try_with_core(|core| core.config.fast_mode_supported()).unwrap_or(false);
            let active = supported && try_with_session(|s| s.operations().fast_mode()).unwrap_or(false);
            let out = lua.create_table()?;
            out.set("supported", supported)?;
            out.set("active", active)?;
            Ok(out)
        },
    )?;
    m.live_only_fn(
        "set_fast",
        "Enable or disable accelerated inference for the current session. See `fast()`.",
        &["enabled"],
        move |_, enabled: bool| crate::lua::control::set(SessionChange::SetFastMode { enabled }),
    )?;
    m.live_only_fn(
        "set",
        "Switch the active model by key. Errors when the name cannot be resolved.",
        &["name"],
        move |_, model: String| crate::lua::control::set(SessionChange::SetModel { model }),
    )?;
    Ok(())
}
