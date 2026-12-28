//! Project membership and independent session directory grants.
use crate::host::SessionChange;
use crate::lua::control;
use crate::lua::doc::{Home, Tier};
use crate::lua::module::LuaMod;
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;

/// A checkout in the session. Use `root` as identity, not the display label.
#[derive(LuaOpts)]
#[lua(name = "smelt.workspace.Project")]
struct Project {
    /// Checkout root.
    root: String,
    /// Name of the root directory.
    name: String,
    /// Unique among the current checkouts, including linked worktrees.
    label: String,
    /// Whether this is the session's current checkout.
    active: bool,
    /// Whether the checkout is a git repository.
    git: bool,
}

impl IntoLua for Project {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let row = lua.create_table_with_capacity(0, 5)?;
        row.raw_set("root", self.root)?;
        row.raw_set("name", self.name)?;
        row.raw_set("label", self.label)?;
        row.raw_set("active", self.active)?;
        row.raw_set("git", self.git)?;
        Ok(LuaValue::Table(row))
    }
}

#[derive(LuaAlias)]
#[lua(
    name = "smelt.permissions.DirectoryAccess",
    mirror = "crate::permissions::DirectoryAccess"
)]
enum DirectoryAccess {
    Read,
    Write,
}

/// An explicit session grant, independent of project membership.
#[derive(LuaOpts)]
#[lua(name = "smelt.permissions.DirectoryGrant")]
struct DirectoryGrant {
    /// Granted directory.
    root: String,
    /// What tools may do below it.
    access: DirectoryAccess,
}

impl IntoLua for DirectoryGrant {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let row = lua.create_table_with_capacity(0, 2)?;
        row.raw_set("root", self.root)?;
        row.raw_set("access", self.access)?;
        Ok(LuaValue::Table(row))
    }
}

fn update(change: SessionChange) -> (Option<bool>, Option<String>) {
    match control::apply(change) {
        Ok(()) => (Some(true), None),
        Err(error) => (None, Some(error)),
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    use SessionChange::*;
    let workspace = LuaMod::public(
        lua,
        smelt,
        "workspace",
        "Projects attached to the current session.",
        Tier::Host,
    )?
    .at(Home::Change);
    workspace.at(Home::State).live_only_fn(
        "projects",
        "List attached projects, active first.",
        &[],
        |_, ()| {
            crate::host::try_with_core(|host| {
                let projects = &host.projects;
                projects
                    .iter()
                    .enumerate()
                    .map(|(index, p)| Project {
                        root: p.active_root.display().to_string(),
                        name: p.project_name.clone(),
                        label: projects.label(p),
                        active: index == 0,
                        git: p.repository_key.is_some(),
                    })
                    .collect::<Vec<_>>()
            })
            .ok_or_else(|| LuaError::runtime("no session is running"))
        },
    )?;
    workspace.live_only_fn(
        "attach",
        "Include a project root in the session without loading its Lua. Returns true, or `(nil, err)`.",
        &["path"],
        move |_, path: String| Ok(update(AttachProject { path: path.into() })),
    )?;
    workspace.live_only_fn(
        "detach",
        "Remove an inactive project without revoking explicit directory access. Returns true, or `(nil, err)`.",
        &["path"],
        move |_, path: String| Ok(update(DetachProject { path: path.into() })),
    )?;

    let permissions = LuaMod::extend(
        lua,
        smelt.get("permissions")?,
        "smelt.permissions",
        Tier::Host,
    )
    .at(Home::Change);
    permissions.at(Home::State).live_only_fn(
        "directories",
        "List explicit session directory grants.",
        &[],
        |_, ()| {
            Ok(crate::host::try_with_session_core(|core| {
                core.permissions
                    .directories()
                    .iter()
                    .map(|(path, access)| DirectoryGrant {
                        root: path.display().to_string(),
                        access: (*access).into(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default())
        },
    )?;
    permissions.live_only_fn(
        "grant_directory",
        "Set read or write access to a directory without attaching a project. Returns true, or `(nil, err)`.",
        &["path", "access"],
        move |_, (path, access): (String, DirectoryAccess)| {
            Ok(update(GrantDirectory {
                path: path.into(),
                access: access.into(),
            }))
        },
    )?;
    permissions.live_only_fn(
        "revoke_directory",
        "Remove an explicit session directory grant. Returns true, or `(nil, err)`.",
        &["path"],
        move |_, path: String| Ok(update(RevokeDirectory { path: path.into() })),
    )?;
    Ok(())
}
