//! `smelt.sandbox` - the OS sandbox that confines commands to the workspace.

use crate::lua::doc::{Home, Tier};
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use crate::permissions::{Access, PathRules};
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "sandbox",
        "The OS sandbox (bubblewrap on Linux, Seatbelt on macOS) that confines commands to what their access allows, so a mistake cannot change files outside the project. Every command may write the temp directories. A `write` command may also change the workspace and `allow` paths (see `smelt.permissions.paths`). The paths the access may not read are hidden. The network stays open: it is a convenience, not a security boundary.",
        Tier::Host,
    )?;
    m.at(Home::Session).fn_(
        "status",
        "Return `{ available = boolean, backend = string?, reason = string? }`. `backend` is `\"bwrap\"` or `\"seatbelt\"`; `reason` explains why the sandbox is unavailable.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let status = lua.create_table()?;
            match smelt_sandbox::backend() {
                Ok(backend) => {
                    status.set("available", true)?;
                    status.set("backend", backend.name())?;
                }
                Err(reason) => {
                    status.set("available", false)?;
                    status.set("reason", reason)?;
                }
            }
            Ok(status)
        },
    )?;
    Ok(())
}

/// The sandbox for the commands that the tool call running now starts, or
/// `None` outside a tool call. See [`CallConfinement`].
pub(crate) fn current(
    shared: &LuaShared,
    scan_root: Option<&std::path::Path>,
) -> LuaResult<Option<smelt_sandbox::Policy>> {
    use smelt_tools::Confinement;
    match CallConfinement::current(shared)? {
        Some(call) => call.sandbox(scan_root).map_err(LuaError::RuntimeError),
        None => Ok(None),
    }
}

/// What the tool call running now may touch: the path rules of its mode at
/// its sandbox access.
pub(crate) struct CallConfinement {
    rules: PathRules,
    access: Access,
    hidden_env: Vec<String>,
}

impl CallConfinement {
    /// The confinement of the tool call running now, or `None` outside a
    /// tool call.
    pub(crate) fn current(shared: &LuaShared) -> LuaResult<Option<Self>> {
        Ok(current_call(shared)?.map(|(rules, access)| Self {
            rules,
            access,
            hidden_env: credential_env(),
        }))
    }
}

impl smelt_tools::Confinement for CallConfinement {
    fn access(&self) -> Access {
        self.access
    }

    fn may_read(&self, path: &std::path::Path) -> bool {
        self.rules.may_read(path, self.access)
    }

    /// `root` narrows where glob rules look for files to hide, for a command
    /// that reads only beneath it.
    ///
    /// `None` also runs the command unconfined when the call may do anything
    /// (`full` with nothing to hide), or when this machine has no sandbox and
    /// the call is below `full`. Without a sandbox `bash` counts as `full`, so
    /// it asked first. Fails at `full` with paths to hide and no sandbox.
    fn sandbox(
        &self,
        root: Option<&std::path::Path>,
    ) -> Result<Option<smelt_sandbox::Policy>, String> {
        let rules = match root {
            Some(root) => self.rules.clone().scanning(root),
            None => self.rules.clone(),
        };
        let Some(mut policy) = rules.sandbox(self.access) else {
            return Ok(None);
        };
        match smelt_sandbox::backend() {
            Ok(_) => {
                policy.hidden_env = self.hidden_env.clone();
                // A command that controls another session would act with that
                // session's access. The directory must exist to be hidden.
                #[cfg(unix)]
                if self.access < Access::Full {
                    let sockets = smelt_control::public_status::control_dir()
                        .map_err(|error| format!("cannot protect other sessions: {error}"))?;
                    policy.restrict(sockets, smelt_sandbox::Reach::Hidden);
                }
                Ok(Some(policy))
            }
            Err(_) if self.access < Access::Full => Ok(None),
            Err(reason) => Err(format!(
                "the sandbox is unavailable ({reason}), so this command cannot run while a \"deny\" path rule exists"
            )),
        }
    }
}

/// The path rules and the sandbox access of the tool call running now, or
/// `None` outside a tool call.
pub(crate) fn current_call(shared: &LuaShared) -> LuaResult<Option<(PathRules, Access)>> {
    let Some(invocation) = crate::lua::current_tool_invocation() else {
        return Ok(None);
    };
    let call = shared
        .call_sandboxes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&invocation.invocation_id)
        .cloned();
    call.map(|call| {
        super::permissions::path_rules(shared, call.mode.as_str()).map(|rules| (rules, call.access))
    })
    .transpose()
}

/// The environment variables that hold smelt's provider credentials: each
/// provider's `api_key_env`, the web search key, and the OAuth token
/// variables.
fn credential_env() -> Vec<String> {
    let configured = crate::host::try_with_core(|core| {
        core.config
            .providers
            .iter()
            .filter_map(|provider| provider.api_key_env.clone())
            .chain(std::iter::once(
                core.config.settings.brave_search_api_key_env.clone(),
            ))
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    let mut names: Vec<String> = configured
        .into_iter()
        .chain(smelt_llm::auth::CREDENTIAL_ENVS.map(String::from))
        .filter(|name| !name.is_empty())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}
