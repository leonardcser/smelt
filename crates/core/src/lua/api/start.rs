//! What the running task may start, and `smelt.sessions.start`.
use crate::host::{with_core, with_session};
use crate::lua::{value, LuaJson, LuaShared};
use crate::permissions::Access;
use crate::starter::Starter;
use mlua::prelude::*;
use smelt_control::Start;

impl Starter {
    pub(super) fn current(shared: &LuaShared) -> LuaResult<Self> {
        let (session, mode, modes) = with_session(|session| {
            let mode = session.status().mode;
            (session.session_id(), mode, session.operations().modes())
        })?;
        let (launcher, storage) = with_core(|core| {
            let config = shared.config_args();
            let launcher = crate::sessions::launcher(core.env.exe(), core.env.state_dir(), config);
            (launcher, core.sessions.clone())
        })?;
        let own = modes.get(&mode).map_or(Access::Read, |mode| mode.access);
        // An approved call may do more than its mode.
        let (rules, access) = match super::sandbox::current_call(shared)? {
            Some((rules, call)) => (rules, own.max(call)),
            None => (super::permissions::path_rules(shared, &mode)?, own),
        };
        Ok(Self {
            session,
            cwd: shared.evaluation_cwd(),
            mode,
            modes,
            access,
            rules,
            launcher,
            storage,
        })
    }
}

/// Returns the task that ends with what `options` started.
pub(super) fn start(lua: &Lua, shared: &LuaShared, options: LuaTable) -> LuaResult<u64> {
    crate::lua::require_local()?;
    let start: Start = serde_json::from_value(value::table_to_json(lua, &options)?)
        .map_err(|error| LuaError::runtime(format!("smelt.sessions.start: {error}")))?;
    let starter = Starter::current(shared)?;
    Ok(shared.start_cancellable(async move {
        let started = starter.start(start).await.map_err(|e| e.to_string())?;
        LuaJson::new(started)
    }))
}
