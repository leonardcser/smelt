//! Internal notebook capabilities: read, apply, and compute preview data for notebook edits.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::value;
use mlua::prelude::*;
use std::collections::HashMap;

pub(super) fn register(lua: &Lua, shared: &std::sync::Arc<crate::lua::LuaShared>) -> LuaResult<()> {
    let m = LuaMod::internal(
        lua,
        "notebook",
        "Read notebook cells, apply edits, and compute preview data for the notebook tools.",
        Tier::Host,
    )?;
    let preview_context = std::sync::Arc::clone(shared);
    m.private_live_only_fn(
        "__start_prepare_edit",
        &["task_id", "args"],
        move |lua, (task_id, args): (u64, mlua::Table)| -> LuaResult<()> {
            let mut args = value::table_to_object(lua, &args)
                .map_err(|error| LuaError::RuntimeError(format!("notebook preparation: {error}")))?;
            resolve_notebook_path(&mut args, &preview_context);
            let files = crate::host::try_with_core(|core| core.files.clone());
            let workspace = preview_context.workspace();
            preview_context.resume_sink().spawn_blocking_resolve(task_id, move || {
                let Some(files) = files else { return serde_json::json!({ "err": "notebook: no runtime host" }); };
                let path = args.get("notebook_path").and_then(serde_json::Value::as_str).unwrap_or_default();
                let cached = match smelt_tools::fs::verified_file_state(workspace.as_ref(), &files, path, "notebook", None) {
                    Ok(cached) => cached,
                    Err(error) => return serde_json::json!({ "err": error }),
                };
                let preview = smelt_tools::notebook::preview_render_data(&cached.content, &args).map(|data| serde_json::json!({
                    "edit_mode": data.edit_mode, "path": data.path, "title": data.title(),
                    "syntax_ext": data.syntax_ext(), "old_source": data.old_source, "new_source": data.new_source,
                }));
                serde_json::json!({ "preview": preview, "revision": cached.revision })
            });
            Ok(())
        },
    )?;

    {
        let context = std::sync::Arc::clone(shared);
        let sink = shared.resume_sink();
        m.private_live_only_fn(
            "__start_apply_edit",
            &["task_id", "args", "expected_revision"],
            move |lua,
                  (task_id, args, expected_revision): (u64, mlua::Table, Option<u64>)|
                  -> LuaResult<()> {
                let mut args_map = value::table_to_object(lua, &args)
                    .map_err(|e| LuaError::RuntimeError(format!("notebook edit: {e}")))?;
                resolve_notebook_path(&mut args_map, &context);
                let cwd = context.evaluation_cwd();
                let home = context.runtime_home();
                let files = crate::host::try_with_core(|core| core.files.clone());
                let Some(files) = files else {
                    sink.resolve_json(
                        task_id,
                        serde_json::json!({ "err": "notebook edit: no runtime host" }),
                    );
                    return Ok(());
                };
                let workspace = context.workspace();
                sink.clone().spawn_blocking_resolve(task_id, move || {
                    let edit = smelt_tools::notebook::NotebookEdit {
                        workspace: workspace.as_ref(),
                        files: &files,
                        cwd: &cwd,
                        home: &home,
                        prepared_revision: expected_revision,
                    };
                    match smelt_tools::notebook::apply_edit(&args_map, &edit) {
                        Ok(outcome) => serde_json::json!({
                            "message": outcome.message,
                            "metadata": outcome.metadata,
                        }),
                        Err(err) => serde_json::json!({ "err": err }),
                    }
                });
                Ok(())
            },
        )?;
    }

    Ok(())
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
