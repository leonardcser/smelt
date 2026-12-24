//! Calls between a UI and the session it shows. `bootstrap/remote.lua` decides
//! which functions they are for.

use crate::host::with_session;
use crate::lua::doc::Tier;
use crate::lua::lua_type::LuaType;
use crate::lua::module::LuaMod;
use crate::lua::{current_task_cancel, value, LuaShared};
use mlua::prelude::*;
use serde_json::json;
use smelt_control::{Answered, Doing, Program};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// A call that runs in the session, which stops with the task that waits.
struct RemoteCall {
    /// Empty once it is over.
    doing: Arc<Mutex<Option<Doing>>>,
    shared: Arc<LuaShared>,
}

impl LuaType for RemoteCall {
    fn lua_type() -> String {
        "userdata".into()
    }
}

impl LuaUserData for RemoteCall {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("next", |_, this, ()| {
            let wait = this.shared.next_external_id();
            let cancel = current_task_cancel().unwrap_or_default();
            let slot = this.doing.clone();
            let next = async move {
                let mut slot = slot.lock().await;
                let doing = slot.as_mut().ok_or("the call is over")?;
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err("cancelled".into()),
                    next = doing.next() => match next {
                        Answered::Part(part) => return Ok(part),
                        Answered::Done(Ok(acted)) => Ok(json!({"results": acted["value"]})),
                        Answered::Done(Err(error)) => Err(error.to_string()),
                    },
                };
                *slot = None;
                next
            };
            this.shared.resume_sink().spawn_result(wait, next);
            Ok(wait)
        });
    }
}

pub(super) fn register(lua: &Lua, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let shared = Arc::clone(shared);
    let m = LuaMod::internal(
        lua,
        "remote",
        "Calls between a UI and the session it shows.",
        Tier::Host,
    )?;
    // Start `path` with the packed `args` in the session. Each `call:next()` is
    // a wait for a table with either the `callback` that is called and its
    // `args`, or the packed `results`.
    m.private_live_only_fn(
        "__call",
        &["path", "args"],
        move |lua, (path, args): (String, LuaTable)| -> LuaResult<RemoteCall> {
            let count: usize = args.get("n")?;
            let args = (1..=count)
                .map(|index| value::to_json(lua, &args.raw_get::<LuaValue>(index)?))
                .collect::<LuaResult<Vec<_>>>()?;
            let doing = with_session(|session| session.call_elsewhere(path, args))?;
            Ok(RemoteCall {
                doing: Arc::new(Mutex::new(Some(doing.map_err(LuaError::runtime)?))),
                shared: shared.clone(),
            })
        },
    )?;
    // The command that runs `argv` on the machine of the session, on a terminal
    // of this one. Returns `nil, err` if there is none.
    m.private_live_only_fn(
        "__program",
        &["argv", "cwd", "env"],
        |_, (argv, cwd, env): (Vec<String>, String, Option<BTreeMap<String, String>>)| {
            let program = Program {
                argv,
                cwd: Some(cwd),
                env: env.unwrap_or_default().into_iter().collect(),
            };
            let program = with_session(|session| match session.host() {
                Some(host) => host.program(program),
                None => Ok(program),
            })?;
            Ok(match program {
                Ok(program) => (Some(program.argv), None),
                Err(error) => (None, Some(error.to_string())),
            })
        },
    )
}
