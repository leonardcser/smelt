//! Other live sessions of this user, whichever process has them open.
use crate::lua::{doc::Tier, module::LuaMod, LuaJson, LuaShared};
use mlua::prelude::*;
use serde_json::json;
use smelt_control::{public_status::PublicStatus, Client};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn row(status: PublicStatus, places: &mut smelt_worktree::Placer) -> serde_json::Value {
    let report = status.report;
    let (_, same_project) = places.lookup(Path::new(&report.workspace.cwd));
    json!({
        "id": report.session.id,
        "title": report.session.title,
        "cwd": report.workspace.cwd,
        "branch": report.workspace.branch,
        "state": report.state,
        "control": report.control.is_some(),
        "same_project": same_project,
    })
}

pub(super) fn register(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "sessions",
        "Other live sessions on this machine that accept messages.",
        Tier::Host,
    )?;
    let list = Arc::clone(shared);
    m.private_live_only_fn("__list", &[], move |_, ()| {
        let cwd = list.evaluation_cwd();
        let root =
            crate::host::try_with_core(|core| PathBuf::from(&core.config.settings.worktree_root));
        Ok(list.start_blocking(move || {
            let mut places = smelt_worktree::Placer::new(&cwd, root.as_deref());
            let rows: Vec<_> = smelt_control::reachable()?
                .into_iter()
                .map(|status| row(status, &mut places))
                .collect();
            LuaJson::new(rows)
        }))
    })?;
    let message = Arc::clone(shared);
    m.private_live_only_fn(
        "__message",
        &["id", "from", "text"],
        move |_, (id, from, text): (String, String, String)| {
            Ok(message.start(async move {
                Client::new(id)
                    .message(from, text)
                    .await
                    .map(|_| true)
                    .map_err(|error| error.to_string())
            }))
        },
    )
}
