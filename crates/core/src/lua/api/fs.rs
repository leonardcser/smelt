//! `smelt.fs` - filesystem operations, run inline or off the main thread.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::options::validate_keys;
use crate::lua::watchers::WatcherEntry;
use crate::lua::LuaShared;
use crate::permissions::{Access, PathRules};
use mlua::prelude::*;
use notify::RecursiveMode;
use smelt_tools::workspace::{EntryKind, GlobLimits, Workspace, WriteCondition};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let fs = LuaMod::public(
        lua,
        smelt,
        "fs",
        "Filesystem access. Every function yields off the main thread inside a task (`smelt.spawn`, a tool's `execute`) and runs inline elsewhere. Failures return `nil, err`.",
        Tier::Host,
    )?;
    {
        let s = shared.clone();
        fs.private_fn(
            "__query",
            &["op", "args"],
            move |lua, (op, args): (String, mlua::Table)| -> LuaResult<mlua::Value> {
                let op = FsOp::parse(lua, &s, &op, &args, false)?;
                crate::lua::value::from_json(lua, &op.run_payload(s.workspace().as_ref()))
            },
        )?;
    }
    {
        let s = shared.clone();
        fs.private_fn(
            "__effect",
            &["op", "args"],
            move |lua, (op, args): (String, mlua::Table)| -> LuaResult<mlua::Value> {
                let op = FsOp::parse(lua, &s, &op, &args, true)?;
                crate::lua::value::from_json(lua, &op.run_payload(s.workspace().as_ref()))
            },
        )?;
    }
    {
        let s = shared.clone();
        fs.private_fn(
            "__start_query",
            &["task_id", "op", "args"],
            move |lua, (task_id, op, args): (u64, String, mlua::Table)| -> LuaResult<()> {
                let op = FsOp::parse(lua, &s, &op, &args, false)?;
                let workspace = s.workspace();
                s.resume_sink()
                    .spawn_blocking_resolve(task_id, move || op.run_payload(workspace.as_ref()));
                Ok(())
            },
        )?;
    }
    {
        let s = shared.clone();
        fs.private_fn(
            "__start_effect",
            &["task_id", "op", "args"],
            move |lua, (task_id, op, args): (u64, String, mlua::Table)| -> LuaResult<()> {
                let op = FsOp::parse(lua, &s, &op, &args, true)?;
                let workspace = s.workspace();
                s.resume_sink()
                    .spawn_blocking_resolve(task_id, move || op.run_payload(workspace.as_ref()));
                Ok(())
            },
        )?;
    }

    let completion_context = Arc::clone(shared);
    fs.private_fn(
        "__complete_path",
        &["dir", "prefix", "opts"],
        move |lua,
              (dir, prefix, opts): (String, String, Option<mlua::Table>)|
              -> LuaResult<(Option<mlua::Table>, Option<String>)> {
            let limit = opts
                .as_ref()
                .and_then(|t| t.get::<Option<u64>>("limit").ok().flatten())
                .map(|n| n as usize)
                .unwrap_or(200);
            let insert_prefix = opts
                .as_ref()
                .and_then(|t| t.get::<Option<String>>("insert_prefix").ok().flatten())
                .unwrap_or_else(|| default_insert_prefix(&dir));
            let scan_dir = completion_context.resolve_project_path(&dir);
            let workspace = completion_context.workspace();
            match complete_path_rows(
                workspace.as_ref(),
                &scan_dir,
                &prefix,
                &insert_prefix,
                limit,
            ) {
                Ok(rows) => complete_path_to_lua(lua, rows).map(|table| (Some(table), None)),
                Err(err) => Ok((None, Some(err.to_string()))),
            }
        },
    )?;

    let staleness_context = Arc::clone(shared);
    fs.private_fn(
        "__staleness_error",
        &["p", "noun"],
        move |_, (p, noun): (String, String)| -> LuaResult<Option<String>> {
            let p = staleness_context.resolve_project_path(p);
            let workspace = staleness_context.workspace();
            Ok(crate::host::try_with_core(|core| {
                smelt_tools::fs::staleness_error(
                    workspace.as_ref(),
                    &core.files,
                    &p.to_string_lossy(),
                    &noun,
                )
            })
            .flatten())
        },
    )?;

    {
        let s = shared.clone();
        fs.private_fn(
            "__watch_register",
            &["path", "opts"],
            move |_,
                  (path, opts): (String, Option<mlua::Table>)|
                  -> LuaResult<(Option<u64>, Option<String>)> {
                let recursive = opts
                    .as_ref()
                    .and_then(|t| t.get::<Option<bool>>("recursive").ok().flatten())
                    .unwrap_or(true);
                let mode = if recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                };
                let id = s.next_watcher_id.fetch_add(1, Ordering::Relaxed);
                let entry = match WatcherEntry::new(
                    s.resolve_project_path(path),
                    mode,
                    s.resume_sink(),
                    s.is_live(),
                ) {
                    Ok(entry) => entry,
                    Err(error) => return Ok((None, Some(error))),
                };
                if let Ok(mut map) = s.watchers.lock() {
                    map.insert(id, entry);
                }
                Ok((Some(id), None))
            },
        )?;
    }

    {
        let s = shared.clone();
        fs.private_fn(
            "__watch_arm",
            &["watcher_id", "task_id"],
            move |_, (watcher_id, task_id): (u64, u64)| -> LuaResult<()> {
                let sink = s.resume_sink();
                let Ok(map) = s.watchers.lock() else {
                    sink.resolve_json(task_id, serde_json::Value::Null);
                    return Ok(());
                };
                let Some(entry) = map.get(&watcher_id) else {
                    sink.resolve_json(task_id, serde_json::Value::Null);
                    return Ok(());
                };
                let drained = {
                    let Ok(mut st) = entry.state.lock() else {
                        sink.resolve_json(task_id, serde_json::Value::Null);
                        return Ok(());
                    };
                    if st.closed {
                        sink.resolve_json(task_id, serde_json::Value::Null);
                        return Ok(());
                    }
                    if st.pending.is_empty() {
                        st.armed = Some(task_id);
                        None
                    } else {
                        Some(std::mem::take(&mut st.pending))
                    }
                };
                if let Some(events) = drained {
                    sink.resolve_json(task_id, serde_json::Value::Array(events));
                }
                Ok(())
            },
        )?;
    }

    {
        let s = shared.clone();
        fs.private_fn(
            "__watch_stop",
            &["watcher_id"],
            move |_, watcher_id: u64| -> LuaResult<()> {
                let entry = s
                    .watchers
                    .lock()
                    .ok()
                    .and_then(|mut m| m.remove(&watcher_id));
                if let Some(entry) = entry {
                    let armed = entry.state.lock().ok().and_then(|mut st| {
                        st.closed = true;
                        st.armed.take()
                    });
                    if let Some(task_id) = armed {
                        s.resume_sink()
                            .resolve_json(task_id, serde_json::Value::Null);
                    }
                }
                Ok(())
            },
        )?;
    }

    Ok(())
}

/// One `smelt.fs` operation, parsed on the Lua thread and run either inline or
/// on the blocking pool. Queries only look; effects change the filesystem and
/// are unavailable while a Lua candidate loads.
enum FsOp {
    Read {
        path: PathBuf,
        max_bytes: Option<usize>,
    },
    Stat {
        path: PathBuf,
    },
    ReadDir {
        path: PathBuf,
    },
    Glob {
        pattern: String,
        path: PathBuf,
        max: usize,
        max_scanned: usize,
        timeout: std::time::Duration,
        readable: Option<(PathRules, Access)>,
    },
    Write {
        path: PathBuf,
        contents: Vec<u8>,
    },
    Mkdir {
        path: PathBuf,
    },
    Remove {
        path: PathBuf,
        recursive: bool,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    Copy {
        from: PathBuf,
        to: PathBuf,
    },
}

impl FsOp {
    fn parse(
        lua: &Lua,
        shared: &LuaShared,
        op: &str,
        args: &mlua::Table,
        effect: bool,
    ) -> LuaResult<Self> {
        if effect {
            crate::lua::doc::require_live(lua, &format!("smelt.fs.{op}"))?;
        }
        let path = |key: &str| -> LuaResult<PathBuf> {
            Ok(shared.resolve_project_path(args.get::<String>(key)?))
        };
        let opts = |keys: &[&str]| -> LuaResult<Option<mlua::Table>> {
            let opts: Option<mlua::Table> = args.get("opts")?;
            if let Some(opts) = &opts {
                validate_keys(opts, keys, &format!("smelt.fs.{op}"))?;
            }
            Ok(opts)
        };
        let parsed = match op {
            "read" => {
                let opts = opts(&["max_bytes"])?;
                FsOp::Read {
                    path: path("path")?,
                    max_bytes: opts.map(|o| o.get("max_bytes")).transpose()?.flatten(),
                }
            }
            "stat" => FsOp::Stat {
                path: path("path")?,
            },
            "read_dir" => FsOp::ReadDir {
                path: path("path")?,
            },
            "glob" => {
                let opts = opts(&["max", "max_scanned", "timeout_ms"])?;
                let get = |key: &str| -> LuaResult<Option<u64>> {
                    Ok(opts.as_ref().map(|o| o.get(key)).transpose()?.flatten())
                };
                FsOp::Glob {
                    pattern: args.get("pattern")?,
                    path: shared.resolve_project_path(
                        args.get::<Option<String>>("path")?.unwrap_or_default(),
                    ),
                    max: get("max")?.map_or(200, |n| n as usize),
                    max_scanned: get("max_scanned")?.map_or(100_000, |n| n as usize),
                    timeout: std::time::Duration::from_millis(get("timeout_ms")?.unwrap_or(30_000)),
                    // Inside a tool call, skip the files the call may not read.
                    readable: super::sandbox::current_call(shared)?,
                }
            }
            "write" => FsOp::Write {
                path: path("path")?,
                contents: args.get::<mlua::LuaString>("contents")?.as_bytes().to_vec(),
            },
            "mkdir" => FsOp::Mkdir {
                path: path("path")?,
            },
            "remove" => {
                let opts = opts(&["recursive"])?;
                FsOp::Remove {
                    path: path("path")?,
                    recursive: opts
                        .map(|o| o.get::<Option<bool>>("recursive"))
                        .transpose()?
                        .flatten()
                        .unwrap_or(false),
                }
            }
            "rename" => FsOp::Rename {
                from: path("from")?,
                to: path("to")?,
            },
            "copy" => FsOp::Copy {
                from: path("from")?,
                to: path("to")?,
            },
            _ => {
                return Err(LuaError::external(format!(
                    "smelt.fs: unknown operation {op:?}"
                )))
            }
        };
        if parsed.is_effect() != effect {
            return Err(LuaError::external(format!(
                "smelt.fs: misrouted operation {op:?}"
            )));
        }
        Ok(parsed)
    }

    fn is_effect(&self) -> bool {
        matches!(
            self,
            FsOp::Write { .. }
                | FsOp::Mkdir { .. }
                | FsOp::Remove { .. }
                | FsOp::Rename { .. }
                | FsOp::Copy { .. }
        )
    }

    /// Run the operation as `{ value }` on success or `{ err }` on failure.
    fn run_payload(self, workspace: &dyn Workspace) -> serde_json::Value {
        match self.run(workspace) {
            Ok(value) => serde_json::json!({ "value": value }),
            Err(err) => serde_json::json!({ "err": err }),
        }
    }

    fn run(self, workspace: &dyn Workspace) -> Result<serde_json::Value, String> {
        let io = |err: std::io::Error| err.to_string();
        Ok(match self {
            FsOp::Read { path, max_bytes } => {
                // A few bytes past the limit, so the cut sees whole characters.
                let read = workspace
                    .read(&path, max_bytes.map(|max| max.saturating_add(4)))
                    .map_err(io)?;
                match max_bytes {
                    Some(max_bytes) => smelt_tools::fs::decode_limited(&read.bytes, max_bytes),
                    None => read.into_text().map_err(io)?,
                }
                .into()
            }
            FsOp::Stat { path } => {
                let meta = workspace.metadata(&path).map_err(io)?;
                serde_json::json!({
                    "kind": meta.kind.as_str(),
                    "size": meta.len,
                    "mtime_ms": meta.mtime_ms,
                })
            }
            FsOp::ReadDir { path } => workspace
                .read_dir(&path)
                .map_err(io)?
                .into_iter()
                .map(|entry| entry.path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .into(),
            FsOp::Glob {
                pattern,
                path,
                max,
                max_scanned,
                timeout,
                readable,
            } => {
                let mut search = workspace.glob(
                    &pattern,
                    &path,
                    GlobLimits {
                        max,
                        max_scanned: Some(max_scanned),
                        timeout: Some(timeout),
                    },
                )?;
                search.matches.sort_by_key(|m| std::cmp::Reverse(m.mtime));
                let paths: Vec<String> = search
                    .matches
                    .into_iter()
                    .map(|m| m.path)
                    .filter(|found| {
                        readable.as_ref().is_none_or(|(rules, access)| {
                            rules.may_read(&path.join(found), *access)
                        })
                    })
                    .collect();
                serde_json::json!({
                    "paths": paths,
                    "scanned": search.scanned,
                    "truncated": search.match_limit_hit,
                    "scan_limit_hit": search.scan_limit_hit,
                    "timed_out": search.timed_out,
                })
            }
            FsOp::Write { path, contents } => {
                workspace
                    .write(&path, &contents, WriteCondition::Always)
                    .map_err(|err| err.to_string())?;
                true.into()
            }
            FsOp::Mkdir { path } => {
                workspace.create_dir_all(&path).map_err(io)?;
                true.into()
            }
            FsOp::Remove { path, recursive } => {
                workspace.remove(&path, recursive).map_err(io)?;
                true.into()
            }
            FsOp::Rename { from, to } => {
                workspace.rename(&from, &to).map_err(io)?;
                true.into()
            }
            FsOp::Copy { from, to } => {
                workspace.copy(&from, &to).map_err(io)?;
                true.into()
            }
        })
    }
}

#[derive(Debug)]
struct PathCompletionRow {
    label: String,
    path: String,
    insert_text: String,
    kind: &'static str,
}

fn complete_path_rows(
    workspace: &dyn Workspace,
    dir: &std::path::Path,
    prefix: &str,
    insert_prefix: &str,
    limit: usize,
) -> std::io::Result<Vec<PathCompletionRow>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let include_hidden = prefix.starts_with('.');
    let mut rows = Vec::new();
    for entry in workspace.read_dir(dir)? {
        let Some(name) = entry
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if name.is_empty()
            || (!include_hidden && name.starts_with('.'))
            || !name.starts_with(prefix)
        {
            continue;
        }
        let is_dir = entry.kind == EntryKind::Dir;
        let label = if is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };
        rows.push(PathCompletionRow {
            insert_text: format!("{insert_prefix}{label}"),
            label,
            path: entry.path.to_string_lossy().into_owned(),
            kind: if is_dir { "dir" } else { "file" },
        });
    }
    rows.sort_by_cached_key(|row| {
        (
            kind_rank(row.kind),
            row.label.to_lowercase(),
            row.label.clone(),
        )
    });
    if rows.len() > limit {
        rows.truncate(limit);
    }
    Ok(rows)
}

fn kind_rank(kind: &str) -> u8 {
    match kind {
        "dir" => 0,
        _ => 1,
    }
}

fn default_insert_prefix(dir: &str) -> String {
    if dir.is_empty() {
        String::new()
    } else if dir.ends_with(std::path::MAIN_SEPARATOR) {
        dir.to_owned()
    } else {
        format!("{dir}{}", std::path::MAIN_SEPARATOR)
    }
}

fn complete_path_to_lua(lua: &Lua, rows: Vec<PathCompletionRow>) -> LuaResult<mlua::Table> {
    let table = lua.create_table()?;
    table.set("status", if rows.is_empty() { "empty" } else { "ready" })?;
    table.set("ready", true)?;
    let items = lua.create_table_with_capacity(rows.len(), 0)?;
    for (idx, row) in rows.into_iter().enumerate() {
        let item = lua.create_table_with_capacity(0, 6)?;
        item.set("label", row.label)?;
        item.set("path", row.path)?;
        item.set("insert_text", row.insert_text)?;
        item.set("kind", row.kind)?;
        if row.kind == "dir" {
            item.set("description", "directory")?;
        }
        items.raw_set(idx + 1, item)?;
    }
    table.set("items", items)?;
    Ok(table)
}
