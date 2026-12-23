//! `smelt.worktree` - managed git worktrees: where they live, listing them and
//! entering one. `enter` and `list` are yielding wrappers in `bootstrap/async.lua`.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::LuaJson;
use std::sync::Arc;

/// Options of `smelt.worktree.enter`.
#[derive(LuaOpts)]
#[lua(name = "smelt.worktree.EnterOpts")]
struct EnterOpts {
    /// Worktree name, normalized to a safe folder and branch name.
    name: String,
    /// Revision a new worktree starts from. Defaults to main, master, or HEAD.
    base: Option<String>,
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::public(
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
                crate::lua::try_with_app(|app| app.worktree_paths()).and_then(
                    |(cwd, root)| {
                        smelt_worktree::managed_dir(&cwd, Some(&root))
                            .map(|dir| dir.to_string_lossy().into_owned())
                    },
                ),
            )
        },
    )?;
    let enter = Arc::clone(&shared.core);
    m.private_live_only_fn(
        "__enter",
        &["opts"],
        move |_, opts: EnterOpts| -> LuaResult<u64> {
            let (cwd, root) = crate::lua::with_app(|app| app.worktree_paths())?;
            Ok(enter.start_blocking(move || {
                let name = opts.name.trim();
                if name.is_empty() {
                    return Err("worktree name is required".into());
                }
                let base = opts.base.as_deref().map(str::trim);
                let info = smelt_worktree::enter_or_create(
                    &cwd,
                    smelt_worktree::WorktreeSpec {
                        name: Some(name),
                        base: base.filter(|base| !base.is_empty()),
                        root: Some(&root),
                    },
                )?;
                LuaJson::new(serde_json::json!({
                    "name": info.name,
                    "branch": info.branch,
                    "path": info.path.display().to_string(),
                    "base": info.base,
                    "created": info.created,
                }))
            }))
        },
    )?;
    let list = Arc::clone(&shared.core);
    m.private_live_only_fn("__list", &[], move |_, ()| -> LuaResult<u64> {
        let (cwd, root) = crate::lua::with_app(|app| app.worktree_paths())?;
        Ok(list.start_blocking(move || {
            let rows: Vec<_> = smelt_worktree::list_managed(&cwd, Some(&root))?
                .into_iter()
                .map(|info| {
                    serde_json::json!({
                        "name": info.name,
                        "branch": info.branch,
                        "path": info.path.display().to_string(),
                        "base": info.base,
                        "current": info.current,
                    })
                })
                .collect();
            LuaJson::new(rows)
        }))
    })
}
