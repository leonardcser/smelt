//! Internal notebook capabilities: read, apply, and compute preview data for notebook edits.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::{value, LuaJson};
use mlua::prelude::*;
use std::collections::HashMap;

pub(super) fn register(lua: &Lua, shared: &std::sync::Arc<crate::lua::LuaShared>) -> LuaResult<()> {
    let m = LuaMod::internal(
        lua,
        "notebook",
        "Read notebook cells, apply edits, and compute preview data for the notebook tools.",
        Tier::Host,
    )?;
    let context = std::sync::Arc::clone(shared);
    m.private_live_only_fn(
        "__prepare_edit",
        &["args"],
        move |lua, args: mlua::Table| -> LuaResult<u64> {
            let mut args = value::table_to_object(lua, &args)
                .map_err(|error| LuaError::RuntimeError(format!("notebook preparation: {error}")))?;
            resolve_notebook_path(&mut args, &context);
            let files = crate::host::try_with_session_core(|core| core.files.clone());
            let workspace = context.workspace();
            Ok(context.start_blocking(move || {
                let files = files.ok_or("notebook: no runtime host")?;
                let path = args.get("notebook_path").and_then(serde_json::Value::as_str).unwrap_or_default();
                let cached = smelt_tools::fs::verified_file_state(workspace.as_ref(), &files, path, "notebook", None)?;
                let preview = smelt_tools::notebook::preview_render_data(&cached.content, &args).map(|data| serde_json::json!({
                    "edit_mode": data.edit_mode, "path": data.path, "title": data.title(),
                    "syntax_ext": data.syntax_ext(), "old_source": data.old_source, "new_source": data.new_source,
                }));
                LuaJson::new(serde_json::json!({ "preview": preview, "revision": cached.revision }))
            }))
        },
    )?;

    let context = std::sync::Arc::clone(shared);
    m.private_live_only_fn(
        "__apply_edit",
        &["args", "expected_revision"],
        move |lua, (args, expected_revision): (mlua::Table, Option<u64>)| -> LuaResult<u64> {
            let mut args = value::table_to_object(lua, &args)
                .map_err(|e| LuaError::RuntimeError(format!("notebook edit: {e}")))?;
            resolve_notebook_path(&mut args, &context);
            let cwd = context.evaluation_cwd();
            let home = context.runtime_home();
            let files = crate::host::try_with_session_core(|core| core.files.clone());
            let workspace = context.workspace();
            Ok(context.start_blocking(move || {
                let edit = smelt_tools::notebook::NotebookEdit {
                    workspace: workspace.as_ref(),
                    files: &files.ok_or("notebook edit: no runtime host")?,
                    cwd: &cwd,
                    home: &home,
                    prepared_revision: expected_revision,
                };
                let outcome = smelt_tools::notebook::apply_edit(&args, &edit)?;
                LuaJson::new(serde_json::json!({
                    "message": outcome.message,
                    "metadata": outcome.metadata,
                }))
            }))
        },
    )
}

fn resolve_notebook_path(
    args: &mut HashMap<String, serde_json::Value>,
    context: &crate::lua::LuaShared,
) {
    let Some(path) = args
        .get("notebook_path")
        .and_then(serde_json::Value::as_str)
    else {
        return;
    };
    let path = context.resolve_project_path(path);
    args.insert(
        "notebook_path".into(),
        serde_json::Value::String(path.to_string_lossy().into_owned()),
    );
}
