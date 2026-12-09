//! `smelt.worktree` - managed git worktrees: where they live, listing them and
//! entering one. `enter` and `list` are yielding wrappers in `bootstrap/async.lua`.

use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "worktree",
        "Managed git worktrees that smelt creates under `smelt.settings.worktree_root`. UiHost-only.",
        Tier::UiHost,
    )?;
    m.fn_(
        "dir",
        "Directory that holds the managed worktrees smelt creates from the current cwd, following `smelt.settings.worktree_root`. Returns `nil` outside a git repository or for an invalid root.",
        &[],
        |_, ()| -> LuaResult<Option<String>> {
            Ok(
                crate::lua::try_with_session_host(|host| host.worktree_paths()).and_then(
                    |(cwd, root)| {
                        smelt_worktree::managed_dir(&cwd, Some(&root))
                            .map(|dir| dir.to_string_lossy().into_owned())
                    },
                ),
            )
        },
    )?;
    let enter_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_enter",
        &["task_id", "name", "base"],
        move |_, (task_id, name, base): (u64, String, Option<String>)| -> LuaResult<()> {
            let (cwd, root) = crate::lua::with_session_host(|host| host.worktree_paths());
            enter_sink.clone().spawn_blocking_resolve(task_id, move || {
                match smelt_worktree::enter_or_create(
                    &cwd,
                    smelt_worktree::WorktreeSpec {
                        name: Some(&name),
                        base: base.as_deref(),
                        root: Some(&root),
                    },
                ) {
                    Ok(info) => serde_json::json!({
                        "name": info.name,
                        "branch": info.branch,
                        "path": info.path.display().to_string(),
                        "base": info.base,
                        "created": info.created,
                    }),
                    Err(error) => serde_json::json!({ "err": error }),
                }
            });
            Ok(())
        },
    )?;
    let list_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_list",
        &["task_id"],
        move |_, task_id: u64| -> LuaResult<()> {
            let (cwd, root) = crate::lua::with_session_host(|host| host.worktree_paths());
            list_sink.clone().spawn_blocking_resolve(task_id, move || {
                match smelt_worktree::list_managed(&cwd, Some(&root)) {
                    Ok(worktrees) => serde_json::json!({
                        "worktrees": worktrees
                            .into_iter()
                            .map(|info| serde_json::json!({
                                "name": info.name,
                                "branch": info.branch,
                                "path": info.path.display().to_string(),
                                "base": info.base,
                                "current": info.current,
                            }))
                            .collect::<Vec<_>>(),
                    }),
                    Err(error) => serde_json::json!({ "err": error }),
                }
            });
            Ok(())
        },
    )?;
    Ok(())
}
