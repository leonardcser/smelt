//! The facts of one tool call, and the permission check on them.
//!
//! Rust works out what a call needs: its mode, its access and the access each
//! declared path needs. The Lua policy `smelt.permissions.check(call)` only
//! decides on those facts. A call that touches a `deny` path is denied before
//! the policy runs.

use std::path::PathBuf;

use mlua::prelude::*;

use super::api::mode::LuaMode;
use super::api::permissions::{path_rules, resolve, LuaAccess};
use super::api::tools::LuaToolAccess;
use super::shared::{lock, CallSandbox};
use super::{LuaShared, ToolAccess};
use crate::modes::Mode;
use crate::permissions::{Access, Intent, PathRules, Rule};

/// Extra facts available for a prepared invocation, a native call, or an approval recheck.
#[derive(Default)]
pub struct PermissionContext<'a> {
    pub invocation_id: Option<protocol::InvocationId>,
    pub access: Option<Access>,
    pub native: Option<&'a protocol::NativeTool>,
}

pub struct PermissionCheck {
    pub decision: protocol::Decision,
    pub access: Access,
    /// The path the prompt names, absolute: the first one that needs the
    /// most access. `None` when the tool declares no paths.
    pub target: Option<PermissionTarget>,
    pub(super) workspace: Option<crate::projects::WorkspaceUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionTarget {
    pub path: PathBuf,
    pub intent: Intent,
    /// An `ask` or `read` rule protects the path.
    pub protected: bool,
    /// What "allow for this session" approves; `None` for a `deny` path.
    pub scope: Option<PathBuf>,
}

/// One path a call declares, with the access it needs.
struct CallPath {
    path: PathBuf,
    intent: Intent,
    access: Access,
}

/// What one tool call needs.
struct Call {
    mode: Mode,
    access: Access,
    /// An MCP server provides the tool.
    mcp: bool,
    paths: Vec<CallPath>,
    workspace: Option<crate::projects::WorkspaceUpdate>,
    /// The first declared path a `deny` rule forbids.
    denied: Option<(PathBuf, Intent)>,
    /// The rules for the declared paths. Empty when there are none, because
    /// resolving rules looks up every path they name.
    rules: PathRules,
}

/// Work out what the call of `tool` with `args` needs in `mode`. `access`
/// is set when the caller already knows it: a native tool, or a pending
/// request checked again. Otherwise a Lua tool's `access` and `paths`
/// declarations give it, an MCP tool's read-only flag does, and anything
/// else is `full`.
fn call(
    lua: &Lua,
    shared: &LuaShared,
    tool: &str,
    args: &mlua::Table,
    prepared: Option<mlua::Table>,
    mode: &protocol::AgentMode,
    access: Option<Access>,
) -> LuaResult<Call> {
    let mode = shared
        .modes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(mode.as_str())
        .cloned()
        .ok_or_else(|| LuaError::RuntimeError(format!("unknown mode `{}`", mode.as_str())))?;
    let declaration = lock(&shared.tools)
        .get(tool)
        .map(|tool| -> LuaResult<_> {
            let access = match &tool.access {
                ToolAccess::Fixed(access) => LuaToolAccess::Fixed((*access).into()),
                ToolAccess::Declared(declare) => {
                    LuaToolAccess::Declared(lua.registry_value(&declare.key)?)
                }
            };
            let paths = tool
                .paths
                .as_ref()
                .map(|paths| lua.registry_value::<mlua::Function>(&paths.key))
                .transpose()?;
            Ok((access, paths))
        })
        .transpose()?;
    let Some((declared, declared_paths)) = declaration else {
        let mcp = crate::host::try_with_session_core(|core| core.mcp_tool_access(tool)).flatten();
        return Ok(Call {
            mode,
            access: access.or(mcp).unwrap_or(Access::Full),
            mcp: mcp.is_some(),
            paths: Vec::new(),
            workspace: None,
            denied: None,
            rules: PathRules::default(),
        });
    };
    let declared: Access = match declared {
        LuaToolAccess::Fixed(access) => access,
        LuaToolAccess::Declared(declare) => {
            declare.call::<LuaAccess>((args.clone(), LuaMode(mode.clone())))?
        }
    }
    .into();
    let operation = prepared
        .as_ref()
        .map(|p| p.raw_get::<Option<String>>("workspace_change"))
        .transpose()?
        .flatten();
    let declared_paths = match declared_paths {
        Some(paths) => Some(
            paths
                .call::<Option<Vec<String>>>((args.clone(), prepared))?
                .unwrap_or_default(),
        ),
        None => None,
    };
    let intent = match declared {
        Access::Read => Intent::Read,
        Access::Write if tool == "switch_cwd" => Intent::Navigate,
        Access::Write | Access::Full => Intent::Write,
    };
    // Resolve once before policy evaluation. The path shown for approval must
    // be the same canonical target as the membership change.
    let workspace = if let Some(operation) = operation {
        use crate::projects::WorkspaceChange;
        let change = match operation.as_str() {
            "attach" => WorkspaceChange::Attach,
            "detach" => WorkspaceChange::Detach,
            _ => {
                return Err(LuaError::external(
                    "workspace_change must be attach or detach",
                ))
            }
        };
        let (Some([path]), Access::Write) = (declared_paths.as_deref(), declared) else {
            return Err(LuaError::external(
                "workspace changes require one declared write path",
            ));
        };
        Some(
            change
                .resolve(resolve(shared, path))
                .map_err(LuaError::external)?,
        )
    } else {
        None
    };
    let rules = match &declared_paths {
        Some(paths) if !paths.is_empty() => path_rules(shared, mode.name.as_str())?,
        _ => PathRules::default(),
    };
    let mut paths = Vec::new();
    let mut denied = None;
    for path in declared_paths.iter().flatten() {
        let path = workspace
            .as_ref()
            .map_or_else(|| resolve(shared, path), |update| update.path.clone());
        match rules.need(&path, intent) {
            Some(access) => paths.push(CallPath {
                path,
                intent,
                access,
            }),
            None => {
                denied = Some((path, intent));
                break;
            }
        }
    }
    let access = access.unwrap_or_else(|| {
        let most = paths.iter().map(|path| path.access).max();
        match (declared, &declared_paths) {
            (Access::Full, _) => Access::Full,
            // A tool that may change anything it likes is `full`.
            (Access::Write, None) => Access::Full,
            (Access::Read, _) => most.unwrap_or(Access::Read),
            (Access::Write, Some(_)) => most.unwrap_or(Access::Write),
        }
    });
    Ok(Call {
        mode,
        access,
        mcp: false,
        paths,
        workspace,
        denied,
        rules,
    })
}

/// Decide the call of `tool` with `args` in `mode`: run the policy
/// `smelt.permissions.check` on what the call needs. See [`call`] for
/// `access`. `native` names the agent that runs the call with its own tool.
pub(super) fn check(
    lua: &Lua,
    shared: &LuaShared,
    tool: &str,
    args: mlua::Table,
    mode: &protocol::AgentMode,
    context: PermissionContext<'_>,
    prepared: Option<mlua::Table>,
) -> LuaResult<PermissionCheck> {
    let native = context.native;
    let call = call(lua, shared, tool, &args, prepared, mode, context.access)?;
    let target = |path: PathBuf, intent: Intent| PermissionTarget {
        protected: matches!(call.rules.rule(&path), Some(Rule::Ask | Rule::Read)),
        scope: call.rules.scope(&path),
        intent,
        path,
    };
    if let Some((path, intent)) = call.denied.clone() {
        return Ok(PermissionCheck {
            decision: protocol::Decision::Deny,
            workspace: None,
            access: call.access,
            target: Some(target(path, intent)),
        });
    }
    let paths = lua.create_table()?;
    for path in &call.paths {
        let entry = lua.create_table()?;
        entry.set("path", path.path.to_string_lossy())?;
        entry.set("intent", path.intent.as_str())?;
        entry.set("access", path.access.as_str())?;
        paths.push(entry)?;
    }
    let table = lua.create_table()?;
    table.set("tool", tool)?;
    table.set(
        "origin",
        match native {
            Some(native) => native.origin.as_str(),
            None if call.mcp => "mcp",
            None => "smelt",
        },
    )?;
    table.set("native_tool", native.map(|native| native.name.as_str()))?;
    table.set("args", args)?;
    table.set("access", call.access.as_str())?;
    table.set("mode", LuaMode(call.mode.clone()))?;
    table.set("paths", paths)?;
    let smelt: mlua::Table = lua.globals().get("smelt")?;
    let policy: mlua::Function = smelt.get::<mlua::Table>("permissions")?.get("check")?;
    let decision = match policy.call::<String>(table)?.as_str() {
        "allow" => protocol::Decision::Allow,
        "ask" => protocol::Decision::Ask,
        "deny" => protocol::Decision::Deny,
        other => {
            return Err(LuaError::RuntimeError(format!(
                "smelt.permissions.check returned {other}, expected allow, ask or deny"
            )))
        }
    };
    // The prompt names the first path that needs the most.
    let named = call
        .paths
        .iter()
        .fold(None::<&CallPath>, |best, path| match best {
            Some(best) if best.access >= path.access => Some(best),
            _ => Some(path),
        });
    Ok(PermissionCheck {
        workspace: call
            .workspace
            .filter(|_| decision != protocol::Decision::Deny),
        decision,
        access: call.access,
        target: named.map(|path| target(path.path.clone(), path.intent)),
    })
}

/// The sandbox the commands of the call of `tool` with `args` in `mode` run
/// in: the most the call may do without asking again, which is its own
/// access or its mode's, whichever is more.
pub(super) fn sandbox(
    lua: &Lua,
    shared: &LuaShared,
    tool: &str,
    args: &mlua::Table,
    prepared: Option<mlua::Table>,
    mode: &protocol::AgentMode,
) -> LuaResult<CallSandbox> {
    let call = call(lua, shared, tool, args, prepared, mode, None)?;
    Ok(CallSandbox {
        access: call.access.max(call.mode.access),
        mode: call.mode.name,
    })
}
