//! Control authority belongs to the executing task, not to a Lua argument.
use super::task::{controlled, replace_control};
use crate::host::{apply_controlled, apply_local, SessionChange, SessionOps};
use mlua::prelude::*;

pub fn require_local() -> LuaResult<()> {
    if controlled() {
        return Err(LuaError::runtime("operation requires local authority"));
    }
    Ok(())
}

/// A timer, signal listener or model callback may run outside its parent's
/// coroutine. Keep the Lua frame yieldable, including across nested calls.
pub(super) fn capture(lua: &Lua, callback: LuaFunction) -> LuaResult<LuaFunction> {
    if !controlled() {
        return Ok(callback);
    }
    let swap = lua.create_function(|_, active: bool| Ok(replace_control(active)))?;
    lua.load(
        r#"
        local callback, swap = ...
        local pack, unpack, pcall, error = table.pack, table.unpack, pcall, error
        return function(...)
            local previous = swap(true)
            local result = pack(pcall(callback, ...))
            swap(previous)
            if not result[1] then error(result[2], 0) end
            return unpack(result, 2, result.n)
        end
    "#,
    )
    .call((callback, swap))
}

pub(super) fn set(change: SessionChange) -> LuaResult<()> {
    apply(change).map_err(LuaError::RuntimeError)
}

/// Apply a session change under the running task's authority. A handler never
/// waits for a decision: a change that needs one is asked for by its method.
pub(super) fn apply(change: SessionChange) -> Result<(), String> {
    crate::host::try_with_session(|session| apply_to(session.operations(), change))
        .ok_or("no session is running")?
}

/// [`apply`] for a session its caller already holds.
pub fn apply_to(session: &mut dyn SessionOps, change: SessionChange) -> Result<(), String> {
    if !controlled() {
        return apply_local(session, change);
    }
    match apply_controlled(session, change)? {
        None => Ok(()),
        Some(review) => Err(format!(
            "requires approval; call sessions/{}",
            review.method()
        )),
    }
}
