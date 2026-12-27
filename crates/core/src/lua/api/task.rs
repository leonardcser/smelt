//! `smelt.task` - `resume` for the yield-then-resume coroutine bridge, plus
//! the internal id allocator behind `smelt.task.external`.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::{LuaShared, TaskEvent};
use mlua::prelude::*;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "task",
        "Structured concurrency for yielding code: run functions together with `all` and `race`, bound one with `timeout`, and park on an outside completion with `external` until `resume` delivers its value. Call these inside `smelt.spawn` or a tool's `execute`.",
        Tier::Host,
    )?;
    {
        let s = shared.clone();
        m.private_fn("alloc", &[], move |_, ()| Ok(s.next_external_id()))?;
    }
    m.private_fn("in_task", &[], |_, ()| {
        Ok(crate::lua::current_task_cancel().is_some())
    })?;
    m.private_fn("in_command", &[], |_, ()| {
        Ok(crate::lua::current_command_queue_target().is_some())
    })?;
    {
        let s = shared.clone();
        m.fn_(
            "resume",
            "Resume the task parked on `id` by `smelt.task.external`. `value` becomes the return value of `external`.",
            &["id", "value"],
            move |lua, (id, value): (u64, mlua::Value)| -> LuaResult<()> {
                let key = lua.create_registry_value(value)?;
                if let Ok(mut inbox) = s.task_inbox.lock() {
                    inbox.push_back(TaskEvent::ExternalResolved {
                        external_id: id,
                        value: key,
                    });
                }
                s.waker().wake();
                Ok(())
            },
        )?;
    }
    Ok(())
}
