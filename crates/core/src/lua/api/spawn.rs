//! `smelt.spawn` - Lua coroutine on the `LuaTaskRuntime`. Returns a `Reg`
//! whose `:remove()` cancels the task.

use crate::lua::doc::Tier;
use crate::lua::lua_type::LuaCallback;
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::{LuaShared, TaskCompletion, TaskScope};
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.clone(), "smelt", Tier::Host);
    let s = shared.clone();
    m.fn_(
        "spawn",
        "Run `handler` as a coroutine on the Lua task runtime. The handler may yield; its result is discarded. Returns a `Reg` whose `:remove()` cancels the task. Any in-flight `smelt.sleep` / `smelt.task.external` raises `{ kind = \"cancelled\" }` and the coroutine unwinds. Spawns inherit the current task lifecycle; top-level spawns are app-scoped and survive agent-turn interrupts. Switching sessions cancels all tasks. A cancelled task cannot spawn: the call starts nothing and returns an inert `Reg`.",
        &["handler"],
        move |lua, handler: LuaCallback<(), ()>| -> LuaResult<LuaReg> {
            if crate::lua::current_task_cancel().is_some_and(|cancel| cancel.is_cancelled()) {
                return Ok(LuaReg::new(|| false));
            }
            let completion = super::super::task::current_invocation_owner()
                .map(|invocation_id| TaskCompletion::Child {
                    invocation_id,
                    invocation: crate::lua::current_tool_invocation(),
                })
                .unwrap_or(TaskCompletion::FireAndForget);
            let scope = crate::lua::current_task_scope().unwrap_or(TaskScope::App);
            spawn(lua, &s, handler, completion, scope)
        },
    )?;
    let s = shared.clone();
    m.private_fn("spawn_reader", &["handler"], move |lua, handler| {
        spawn(
            lua,
            &s,
            handler,
            TaskCompletion::FireAndForget,
            TaskScope::Generation,
        )
    })?;
    Ok(())
}

fn spawn(
    lua: &Lua,
    shared: &Arc<LuaShared>,
    handler: LuaCallback<(), ()>,
    completion: TaskCompletion,
    scope: TaskScope,
) -> LuaResult<LuaReg> {
    let id = shared
        .tasks
        .lock()
        .map_err(|_| LuaError::RuntimeError("smelt.spawn: task runtime unavailable".into()))?
        .spawn_scoped(
            lua,
            handler.into_inner(),
            mlua::MultiValue::new(),
            completion,
            scope,
            None,
        )?;
    // A ready task is work like any resume: wake the loop so it runs before
    // the next frame instead of waiting on unrelated work.
    shared.waker().wake();
    let shared = shared.clone();
    let lua = lua.weak();
    Ok(LuaReg::new(move || {
        let Some(lua) = lua.try_upgrade() else {
            return false;
        };
        if let Ok(mut rt) = shared.tasks.lock() {
            return rt.cancel_task(&lua, id);
        }
        false
    }))
}
