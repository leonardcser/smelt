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
            preview_context.resume_sink().spawn_blocking_resolve(task_id, move || {
                let Some(files) = files else { return serde_json::json!({ "err": "notebook: no runtime host" }); };
                let path = args.get("notebook_path").and_then(serde_json::Value::as_str).unwrap_or_default();
                if let Some(error) = smelt_tools::fs::staleness_error(&files, path, "notebook") {
                    return serde_json::json!({ "err": error });
                }
                let mtime_ms = match smelt_tools::fs::file_mtime_ms(path) {
                    Ok(mtime) => mtime,
                    Err(error) => return serde_json::json!({ "err": error.to_string() }),
                };
                let preview = smelt_tools::notebook::preview_render_data(&args).map(|data| serde_json::json!({
                    "edit_mode": data.edit_mode, "path": data.path, "title": data.title(),
                    "syntax_ext": data.syntax_ext(), "old_source": data.old_source, "new_source": data.new_source,
                }));
                if smelt_tools::fs::file_mtime_ms(path).ok() != Some(mtime_ms) {
                    return serde_json::json!({ "err": "notebook changed during edit preparation; read the notebook again" });
                }
                serde_json::json!({ "preview": preview, "mtime_ms": mtime_ms })
            });
            Ok(())
        },
    )?;
    m.private_fn("is_notebook_path", &["path"], |_, p: String| {
        Ok(smelt_tools::notebook::is_notebook_path(&p))
    })?;

    {
        let context = std::sync::Arc::clone(shared);
        let sink = shared.resume_sink();
        m.private_fn(
            "__start_read",
            &["task_id", "path", "offset", "limit"],
            move |_, (task_id, path, offset, limit): (u64, String, u64, u64)| -> LuaResult<()> {
                let path = context.resolve_project_path(path);
                sink.clone().spawn_blocking_resolve(
                    task_id,
                    move || match std::fs::read_to_string(&path) {
                        Ok(raw) => match smelt_tools::notebook::render_notebook_text_from_raw(
                            &raw,
                            offset as usize,
                            limit as usize,
                        ) {
                            Ok(content) => {
                                let mtime_ms =
                                    smelt_tools::fs::file_mtime_ms(&path.to_string_lossy())
                                        .unwrap_or(0);
                                serde_json::json!({
                                    "content": content,
                                    "raw": raw,
                                    "mtime_ms": mtime_ms,
                                })
                            }
                            Err(err) => serde_json::json!({ "err": err }),
                        },
                        Err(err) => serde_json::json!({ "err": err.to_string() }),
                    },
                );
                Ok(())
            },
        )?;
    }

    {
        let context = std::sync::Arc::clone(shared);
        let sink = shared.resume_sink();
        m.private_live_only_fn(
            "__start_apply_edit",
            &["task_id", "args", "expected_mtime_ms"],
            move |lua, (task_id, args, expected_mtime_ms): (u64, mlua::Table, Option<u64>)| -> LuaResult<()> {
                let mut args_map = value::table_to_object(lua, &args).map_err(|e| {
                    LuaError::RuntimeError(format!("notebook edit: {e}"))
                })?;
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
                let path = args_map
                    .get("notebook_path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                sink.clone().spawn_blocking_resolve(task_id, move || {
                    let _lock = if !path.is_empty() && std::path::Path::new(&path).exists() {
                        match smelt_tools::fs::try_flock(&path) {
                            Ok(lock) => Some(lock),
                            Err(err) => return serde_json::json!({ "err": err }),
                        }
                    } else {
                        None
                    };
                    if let Some(expected) = expected_mtime_ms {
                        match smelt_tools::fs::file_mtime_ms(&path) {
                            Ok(current) if current == expected => {},
                            Ok(_) => return serde_json::json!({ "err": "notebook changed since edit preparation; read the notebook again" }),
                            Err(error) => return serde_json::json!({ "err": error.to_string() }),
                        }
                    }
                    match smelt_tools::notebook::apply_edit_with_roots(
                        &args_map, &files, &cwd, &home,
                    ) {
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
