//! Project membership and independent session directory grants.
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::{doc::Tier, module::LuaMod};
use smelt_core::projects::WorkspaceChange;

/// A checkout in the session. Use `root` as identity, not the display label.
#[derive(LuaOpts)]
#[lua(name = "smelt.workspace.Project")]
struct Project {
    root: String,
    name: String,
    /// Unique among the current checkouts, including linked worktrees.
    label: String,
    active: bool,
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
    mirror = "smelt_core::permissions::DirectoryAccess"
)]
enum DirectoryAccess {
    Read,
    Write,
}

/// An explicit session grant, independent of project membership.
#[derive(LuaOpts)]
#[lua(name = "smelt.permissions.DirectoryGrant")]
struct DirectoryGrant {
    root: String,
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

fn update(change: WorkspaceChange, path: String) -> LuaResult<(bool, Option<String>)> {
    let result =
        crate::lua::with_session_host(|host| host.update_workspace(change, path.as_ref()))?;
    Ok((result.is_ok(), result.err()))
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    use WorkspaceChange::*;
    let workspace = LuaMod::public(
        lua,
        smelt,
        "workspace",
        "Projects attached to the current session.",
        Tier::UiHost,
    )?;
    workspace.live_only_fn(
        "projects",
        "List attached projects, active first.",
        &[],
        |_, ()| {
            crate::lua::with_session_host(|host| {
                let projects = host.projects();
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
        },
    )?;
    workspace.live_only_fn(
        "attach",
        "Include a project root in the session without loading its Lua.",
        &["path"],
        |_, path| update(Attach, path),
    )?;
    workspace.live_only_fn(
        "detach",
        "Remove an inactive project without revoking explicit directory access.",
        &["path"],
        |_, path| update(Detach, path),
    )?;

    let permissions = LuaMod::extend(
        lua,
        smelt.get("permissions")?,
        "smelt.permissions",
        Tier::UiHost,
    );
    permissions.live_only_fn(
        "directories",
        "List explicit session directory grants.",
        &[],
        |_, ()| {
            crate::lua::with_session_host(|host| {
                host.permissions()
                    .directories()
                    .iter()
                    .map(|(path, access)| DirectoryGrant {
                        root: path.display().to_string(),
                        access: (*access).into(),
                    })
                    .collect::<Vec<_>>()
            })
        },
    )?;
    permissions.live_only_fn(
        "grant_directory",
        "Set read or write access to a directory without attaching a project.",
        &["path", "access"],
        |_, (path, access): (String, DirectoryAccess)| update(Grant(access.into()), path),
    )?;
    permissions.live_only_fn(
        "revoke_directory",
        "Remove an explicit session directory grant.",
        &["path"],
        |_, path| update(Revoke, path),
    )?;
    Ok(())
}
