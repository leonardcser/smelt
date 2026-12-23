//! Starts sessions for Lua, never with more access than the starter has.
use crate::host::{with_core, with_session};
use crate::lua::{value, LuaShared};
use crate::permissions::{Access, Intent, PathRules};
use mlua::prelude::*;
use smelt_control::{Launcher, Start};
use std::path::PathBuf;

/// What the running task may do here.
struct Starter {
    mode: String,
    access: Access,
    rules: PathRules,
}

impl Starter {
    fn current(shared: &LuaShared) -> LuaResult<Self> {
        let mode = with_session(|session| session.status().mode)?;
        let own = access(&mode)?.unwrap_or(Access::Read);
        // An approved call may do more than its mode.
        let (rules, access) = match super::sandbox::current_call(shared)? {
            Some((rules, call)) => (rules, own.max(call)),
            None => (super::permissions::path_rules(shared, &mode)?, own),
        };
        Ok(Self {
            mode,
            access,
            rules,
        })
    }

    /// Why this may not start a session in `mode` that works in `roots`.
    fn refuse(&self, mode: &str, roots: &[PathBuf]) -> LuaResult<Option<String>> {
        let Some(wanted) = access(mode)? else {
            return Ok(Some(format!("unknown mode '{mode}'")));
        };
        if wanted > self.access {
            return Ok(Some(format!(
                "mode '{mode}' has more access than this session"
            )));
        }
        // They become its workspace, which `write` may change.
        let intent = match wanted {
            Access::Read => Intent::Read,
            _ => Intent::Navigate,
        };
        let allowed = |root: &&PathBuf| {
            let need = self.rules.need(root, intent);
            need.is_some_and(|need| need <= self.access)
        };
        let refused = roots.iter().find(|root| !allowed(root));
        Ok(refused.map(|root| format!("this session may not work in {}", root.display())))
    }
}

fn access(mode: &str) -> LuaResult<Option<Access>> {
    with_session(|session| {
        let modes = session.operations().modes();
        modes.get(mode).map(|mode| mode.access)
    })
}

/// Returns the task that ends with the ID of the started session.
pub(super) fn start(lua: &Lua, shared: &LuaShared, options: LuaTable) -> LuaResult<u64> {
    crate::lua::require_local()?;
    let start: Start = serde_json::from_value(value::table_to_json(lua, &options)?)
        .map_err(|error| LuaError::runtime(format!("smelt.sessions.start: {error}")))?;
    let resumed = start.resume.clone();
    let prepared = prepare(shared, start)?;
    Ok(shared.start_cancellable(async move {
        // A running session is as open to this one as any other. Only a
        // process that it starts may not exceed its access.
        if let Some(session) = resumed {
            if let Some(running) = smelt_control::running(&session).map_err(|e| e.to_string())? {
                return Ok(running);
            }
        }
        let (launcher, start) = prepared?;
        launcher
            .start(start)
            .await
            .map_err(|error| error.to_string())
    }))
}

fn prepare(shared: &LuaShared, mut start: Start) -> LuaResult<Result<(Launcher, Start), String>> {
    let (launcher, storage) = with_core(|core| {
        let config = shared.config_args();
        let launcher = crate::sessions::launcher(core.env.exe(), core.env.state_dir(), config);
        (launcher, core.sessions.clone())
    })?;
    let launcher = match launcher {
        Ok(launcher) => launcher,
        Err(error) => return Ok(Err(error)),
    };
    // Every root it works in: its directory and the projects attached to it.
    let roots = match &start.resume {
        Some(id) => match storage.load_state(id) {
            Ok(saved) => {
                start.resume = Some(saved.id);
                let cwd = saved.cwd.unwrap_or_default();
                let projects = saved.projects.into_iter();
                projects.chain([cwd]).map(PathBuf::from).collect()
            }
            Err(error) => return Ok(Err(error.to_string())),
        },
        None => {
            let here = shared.evaluation_cwd();
            let cwd = match &start.cwd {
                Some(cwd) => here.join(cwd),
                None => here,
            };
            start.cwd = Some(cwd.clone());
            vec![cwd]
        }
    };
    let starter = Starter::current(shared)?;
    // A saved session would otherwise return in the mode it was left in.
    let mode = start.mode.get_or_insert_with(|| starter.mode.clone());
    Ok(match starter.refuse(mode, &roots)? {
        Some(reason) => Err(reason),
        None => Ok((launcher, start)),
    })
}
