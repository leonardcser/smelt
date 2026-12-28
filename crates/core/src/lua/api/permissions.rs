//! `smelt.permissions` - path rules and session approvals. The policy
//! function `smelt.permissions.check` is defined in `smelt/permissions.lua`.

use super::mode::LuaModeName;
use crate::host::{try_with_core, try_with_session_core};
use crate::lua::doc::{Home, Tier};
use crate::lua::lua_type::LuaType;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use crate::permissions::{Layer, PathRule, PathRules, Permissions, Rule, WorkspaceRoots};
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What a tool call may change: `"read"` reads files only, `"write"` writes
/// inside the workspace or runs in the write sandbox, `"full"` writes
/// outside the workspace or runs without a sandbox.
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.permissions.Access", mirror = "protocol::Access")]
pub enum LuaAccess {
    Read,
    Write,
    Full,
}

/// What a path rule allows: `"allow"` (like the workspace: reads run, writes
/// need `write`), `"read"` (reads run, writes need `full`), `"ask"` (reads
/// and writes need `full`) or `"deny"` (never).
#[derive(Clone, Copy, Debug, LuaAlias)]
#[lua(name = "smelt.permissions.Rule")]
pub enum LuaRule {
    Allow,
    Read,
    Ask,
    Deny,
}

impl From<LuaRule> for Rule {
    fn from(rule: LuaRule) -> Self {
        match rule {
            LuaRule::Allow => Rule::Allow,
            LuaRule::Read => Rule::Read,
            LuaRule::Ask => Rule::Ask,
            LuaRule::Deny => Rule::Deny,
        }
    }
}

impl From<Rule> for LuaRule {
    fn from(rule: Rule) -> Self {
        match rule {
            Rule::Allow => LuaRule::Allow,
            Rule::Read => LuaRule::Read,
            Rule::Ask => LuaRule::Ask,
            Rule::Deny => LuaRule::Deny,
        }
    }
}

/// A rule to set, or `false` to remove one.
struct LuaRuleEdit(Option<Rule>);

impl LuaType for LuaRuleEdit {
    fn lua_type() -> String {
        format!("{}|false", LuaRule::lua_type())
    }
}

impl FromLua for LuaRuleEdit {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::Boolean(false) => Ok(Self(None)),
            value => LuaRule::from_lua(value, lua)
                .map(|rule| Self(Some(rule.into())))
                .map_err(|_| {
                    LuaError::RuntimeError(
                        "smelt.permissions.paths: each rule must be \"allow\", \"read\", \"ask\", \"deny\" or false".into(),
                    )
                }),
        }
    }
}

/// Options for `smelt.permissions.paths`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.permissions.PathsOpts")]
pub struct LuaPathsOpts {
    /// Set the rules for these modes only. Default: every mode.
    pub modes: Option<Vec<String>>,
}

/// What a session approval covers: one tool, or the paths beneath a
/// directory. Set exactly one field.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.permissions.Target")]
pub struct LuaTarget {
    /// A tool name.
    pub tool: Option<String>,
    /// A path. `~` is the home directory and relative paths start at the
    /// project.
    pub path: Option<String>,
}

enum Approval {
    Tool(String),
    Path(PathBuf),
}

impl LuaTarget {
    fn approval(self, shared: &LuaShared, function: &str) -> LuaResult<Approval> {
        match (self.tool, self.path) {
            (Some(tool), None) => Ok(Approval::Tool(tool)),
            (None, Some(path)) => Ok(Approval::Path(resolve(shared, &path))),
            _ => Err(LuaError::RuntimeError(format!(
                "smelt.permissions.{function}: set exactly one of `tool` and `path`"
            ))),
        }
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "permissions",
        "Decide which agent tool calls run, ask, or are denied. Modes set how much a call may do; path rules (`smelt.permissions.paths`) set where. Wrap `smelt.permissions.check(call)` to change the policy. Approvals last until the session ends.",
        Tier::Host,
    )?;
    {
        let shared = Arc::clone(shared);
        m.at(Home::Change).live_only_fn(
            "allow",
            "Let calls of `target.tool`, or calls that touch only paths beneath `target.path`, run at up to `access` without asking until the session ends. A `deny` rule still wins.",
            &["target", "access"],
            move |_, (target, access): (LuaTarget, LuaAccess)| {
                crate::lua::require_local()?;
                let target = target.approval(&shared, "allow")?;
                try_with_session_core(|core| match target {
                    Approval::Tool(tool) => core.permissions.allow(&tool, access.into()),
                    Approval::Path(path) => core.permissions.allow_path(&path, access.into()),
                });
                Ok(())
            },
        )?;
    }
    {
        let shared = Arc::clone(shared);
        m.at(Home::Session).fn_(
            "allowed",
            "Return true when the user approved `target.tool`, or a directory holding `target.path`, at `access` or more this session.",
            &["target", "access"],
            move |_, (target, access): (LuaTarget, LuaAccess)| {
                let target = target.approval(&shared, "allowed")?;
                Ok(try_with_session_core(|core| match target {
                    Approval::Tool(tool) => core.permissions.allowed(&tool, access.into()),
                    Approval::Path(path) => core.permissions.allowed_path(&path, access.into()),
                })
                .unwrap_or(false))
            },
        )?;
    }
    m.at(Home::Change).live_only_fn(
        "clear",
        "Forget every session approval, for tools and for paths.",
        &[],
        |_, ()| {
            crate::lua::require_local()?;
            try_with_session_core(|core| core.permissions.clear_approvals());
            Ok(())
        },
    )?;
    {
        let shared = Arc::clone(shared);
        m.fn_(
            "paths",
            "Set path rules and return the rules of the layer. `rules` maps a path or glob to a rule, or to `false` to remove one. Each call merges into the rules already set, for every mode or only for `opts.modes`. `~` is the home directory, relative paths start at the project, and `*`, `?` and `**` make a glob (`**/x` matches anywhere). The rule that names the closest ancestor of a path wins; at the same depth a mode rule wins, then the longer pattern.",
            &["rules?", "opts?"],
            move |_,
                  (rules, opts): (
                Option<BTreeMap<String, LuaRuleEdit>>,
                Option<LuaPathsOpts>,
            )|
                  -> LuaResult<BTreeMap<String, LuaRule>> {
                let rules = rules.unwrap_or_default();
                if !rules.is_empty() { crate::lua::require_local()?; }
                for (pattern, edit) in &rules {
                    if pattern.is_empty() {
                        return Err(LuaError::RuntimeError(
                            "smelt.permissions.paths: each key must be a path or glob".into(),
                        ));
                    }
                    if let Some(rule) = edit.0 {
                        PathRule::parse(pattern, rule, Layer::Global, Path::new("/"), Path::new("/"))
                            .map_err(LuaError::RuntimeError)?;
                    }
                }
                let modes = opts.and_then(|opts| opts.modes);
                let layers: Vec<Option<&str>> = match &modes {
                    Some(modes) => modes.iter().map(|mode| Some(mode.as_str())).collect(),
                    None => vec![None],
                };
                let mut set = shared
                    .path_rules
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                for &mode in &layers {
                    let layer = set.layer_mut(mode);
                    for (pattern, edit) in &rules {
                        match edit.0 {
                            Some(rule) => layer.insert(pattern.clone(), rule),
                            None => layer.remove(pattern),
                        };
                    }
                }
                Ok(match layers.first() {
                    Some(&mode) => set
                        .layer_mut(mode)
                        .iter()
                        .map(|(pattern, rule)| (pattern.clone(), (*rule).into()))
                        .collect(),
                    None => BTreeMap::new(),
                })
            },
        )?;
    }
    {
        let shared = Arc::clone(shared);
        m.fn_(
            "rule",
            "Return the rule for `path` in `mode`, a mode or its name (default: the current mode), or nil when no rule names it. The workspace, the temp directories and the session artifacts are `\"allow\"`. Relative paths resolve against the project cwd.",
            &["path", "mode?"],
            move |_, (path, mode): (String, Option<LuaModeName>)| -> LuaResult<Option<LuaRule>> {
                let mode = mode.map_or_else(current_mode, |mode| mode.0);
                let rules = path_rules(&shared, &mode)?;
                Ok(rules.rule(&resolve(&shared, &path)).map(Into::into))
            },
        )?;
    }
    Ok(())
}

/// `path` made absolute against the project cwd, with `~` expanded.
pub(crate) fn resolve(shared: &LuaShared, path: &str) -> PathBuf {
    smelt_paths::path::resolve_from(path, shared.evaluation_cwd(), home())
}

fn home() -> PathBuf {
    try_with_core(|core| core.env.home().clone()).unwrap_or_else(smelt_paths::home_dir)
}

/// The name of the active mode.
pub(crate) fn current_mode() -> String {
    crate::host::SessionStatus::current().map_or_else(
        || protocol::AgentMode::default().as_str().to_owned(),
        |status| status.mode,
    )
}

/// The path rules of `mode`: the rules set with `smelt.permissions.paths`,
/// plus the workspace, the temp directories and the session artifacts.
pub(crate) fn path_rules(shared: &LuaShared, mode: &str) -> LuaResult<PathRules> {
    let cwd = shared.evaluation_cwd();
    let home = home();
    let rules = shared
        .path_rules
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let resolve = |permissions: &Permissions, workspace: &WorkspaceRoots| {
        permissions
            .resolve_rules(workspace, &rules, mode, &cwd, &home)
            .map_err(LuaError::RuntimeError)
    };
    try_with_session_core(|core| resolve(&core.permissions, core.projects.roots()))
        .or_else(|| try_with_core(|core| resolve(&Permissions::default(), core.projects.roots())))
        .unwrap_or_else(|| resolve(&Permissions::default(), &WorkspaceRoots::default()))
}
