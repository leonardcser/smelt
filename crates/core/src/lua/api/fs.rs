//! `smelt.fs` - filesystem operations, run inline or off the main thread.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::options::validate_keys;
use crate::lua::watchers::WatcherEntry;
use crate::lua::LuaShared;
use crate::permissions::{Access, PathRules};
use mlua::prelude::*;
use notify::RecursiveMode;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let fs = LuaMod::supported(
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
                crate::lua::value::from_json(lua, &op.run_payload())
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
                crate::lua::value::from_json(lua, &op.run_payload())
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
                s.resume_sink()
                    .spawn_blocking_resolve(task_id, move || op.run_payload());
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
                s.resume_sink()
                    .spawn_blocking_resolve(task_id, move || op.run_payload());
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
            match complete_path_rows(&scan_dir.to_string_lossy(), &prefix, &insert_prefix, limit) {
                Ok(rows) => complete_path_to_lua(lua, rows).map(|table| (Some(table), None)),
                Err(err) => Ok((None, Some(err.to_string()))),
            }
        },
    )?;

    let file_state_get_context = Arc::clone(shared);
    fs.private_fn(
        "__file_state",
        &["p"],
        move |lua, p: String| -> LuaResult<mlua::Value> {
            let p = file_state_get_context.resolve_project_path(p);
            let Some(state) =
                crate::host::try_with_core(|core| core.files.get(&p.to_string_lossy())).flatten()
            else {
                return Ok(LuaNil);
            };
            let row = lua.create_table()?;
            row.set("content", state.content)?;
            row.set("mtime_ms", state.mtime_ms)?;
            if let Some((offset, limit)) = state.read_range {
                let range = lua.create_table()?;
                range.set("offset", offset as u64)?;
                range.set("limit", limit as u64)?;
                row.set("read_range", range)?;
            }
            Ok(LuaValue::Table(row))
        },
    )?;

    let record_read_context = Arc::clone(shared);
    fs.private_live_only_fn(
        "__record_read",
        &["p", "content", "offset", "limit", "mtime_ms"],
        move |_, (p, content, offset, limit, mtime_ms): (String, String, u64, u64, Option<u64>)| {
            let p = record_read_context.resolve_project_path(p);
            let p = p.to_string_lossy();
            let range = (offset as usize, limit as usize);
            crate::host::try_with_core(|core| match mtime_ms {
                Some(mtime_ms) => core
                    .files
                    .record_read_with_mtime(&p, content, range, mtime_ms),
                None => core.files.record_read(&p, content, range),
            });
            Ok(())
        },
    )?;

    let staleness_context = Arc::clone(shared);
    fs.private_fn(
        "__staleness_error",
        &["p", "noun"],
        move |_, (p, noun): (String, String)| -> LuaResult<Option<String>> {
            let p = staleness_context.resolve_project_path(p);
            Ok(crate::host::try_with_core(|core| {
                smelt_tools::fs::staleness_error(&core.files, &p.to_string_lossy(), &noun)
            })
            .flatten())
        },
    )?;

    {
        let s = shared.clone();
        fs.private_fn(
            "__start_file_info",
            &["task_id", "path"],
            move |_, (task_id, path): (u64, String)| -> LuaResult<()> {
                let path = s.resolve_project_path(path);
                s.resume_sink().spawn_blocking_resolve(task_id, move || {
                    match std::fs::metadata(&path) {
                        Ok(meta) => {
                            if !meta.is_file() {
                                return serde_json::json!({ "err": "not a regular file" });
                            }
                            match std::fs::File::open(&path) {
                                Ok(mut file) => {
                                    use std::io::Read;
                                    let mut sample = vec![0u8; 8192];
                                    let n = match file.read(&mut sample) {
                                        Ok(n) => n,
                                        Err(err) => {
                                            return serde_json::json!({ "err": err.to_string() });
                                        }
                                    };
                                    sample.truncate(n);
                                    let file_kind =
                                        classify_file_sample(&sample, meta.len() > n as u64);
                                    serde_json::json!({
                                        "is_file": true,
                                        "len": meta.len(),
                                        "kind": file_kind,
                                        "mtime_ms": smelt_tools::fs::file_mtime_ms(&path.to_string_lossy()).unwrap_or(0),
                                    })
                                }
                                Err(err) => serde_json::json!({ "err": err.to_string() }),
                            }
                        }
                        Err(err) => serde_json::json!({ "err": err.to_string() }),
                    }
                });
                Ok(())
            },
        )?;
    }

    {
        let s = shared.clone();
        fs.private_fn(
            "__start_read",
            &["task_id", "path"],
            move |_, (task_id, path): (u64, String)| -> LuaResult<()> {
                let path = s.resolve_project_path(path);
                s.resume_sink().spawn_blocking_resolve(task_id, move || {
                    match std::fs::read_to_string(&path) {
                        Ok(content) => {
                            let mtime_ms = smelt_tools::fs::file_mtime_ms(&path.to_string_lossy())
                                .unwrap_or(0);
                            serde_json::json!({ "content": content, "mtime_ms": mtime_ms })
                        }
                        Err(err) => serde_json::json!({ "err": err.to_string() }),
                    }
                });
                Ok(())
            },
        )?;
    }

    {
        let s = shared.clone();
        fs.private_live_only_fn(
            "__start_write_file",
            &["task_id", "path", "contents"],
            move |_, (task_id, path, contents): (u64, String, String)| -> LuaResult<()> {
                let files = crate::host::try_with_core(|core| core.files.clone());
                let Some(files) = files else {
                    s.resume_sink().resolve_json(
                        task_id,
                        serde_json::json!({ "err": "write_file: no app context" }),
                    );
                    return Ok(());
                };
                let path = s.resolve_project_path(path);
                s.resume_sink().spawn_blocking_resolve(task_id, move || {
                    match smelt_tools::fs::checked_write_file(
                        &path.to_string_lossy(),
                        &contents,
                        &files,
                    ) {
                        Ok(bytes) => serde_json::json!({ "bytes": bytes }),
                        Err(err) => serde_json::json!({ "err": err }),
                    }
                });
                Ok(())
            },
        )?;
    }

    {
        let s = shared.clone();
        fs.private_live_only_fn(
            "__start_prepare_edit_file",
            &["task_id", "path", "old_string", "new_string", "replace_all"],
            move |_, (task_id, path, old_string, new_string, replace_all): (u64, String, String, String, bool)| -> LuaResult<()> {
                let files = crate::host::try_with_core(|core| core.files.clone());
                let path = s.resolve_project_path(path);
                s.resume_sink().spawn_blocking_resolve(task_id, move || {
                    let Some(files) = files else { return serde_json::json!({ "err": "edit_file: no app context" }); };
                    match smelt_tools::fs::checked_plan_edit_file(&path.to_string_lossy(), &old_string, &new_string, replace_all, &files) {
                        Ok(prepared) => serde_json::json!({ "old_content": prepared.outcome.old_content, "new_content": prepared.outcome.new_content, "mtime_ms": prepared.mtime_ms }),
                        Err(error) => serde_json::json!({ "err": error }),
                    }
                });
                Ok(())
            },
        )?;
    }

    {
        let s = shared.clone();
        fs.private_live_only_fn(
            "__start_edit_file",
            &[
                "task_id",
                "path",
                "old_string",
                "new_string",
                "replace_all",
                "expected_mtime_ms",
            ],
            move |_,
                  (task_id, path, old_string, new_string, replace_all, expected_mtime_ms): (
                u64,
                String,
                String,
                String,
                bool,
                Option<u64>,
            )|
                  -> LuaResult<()> {
                let files = crate::host::try_with_core(|core| core.files.clone());
                let Some(files) = files else {
                    s.resume_sink().resolve_json(
                        task_id,
                        serde_json::json!({ "err": "edit_file: no app context" }),
                    );
                    return Ok(());
                };
                let path = s.resolve_project_path(path);
                s.resume_sink().spawn_blocking_resolve(task_id, move || {
                    match smelt_tools::fs::checked_edit_file(
                        &path.to_string_lossy(),
                        &old_string,
                        &new_string,
                        replace_all,
                        &files,
                        expected_mtime_ms,
                    ) {
                        Ok(outcome) => serde_json::json!({
                            "old_content": outcome.old_content,
                            "new_content": outcome.new_content,
                        }),
                        Err(err) => serde_json::json!({ "err": err }),
                    }
                });
                Ok(())
            },
        )?;
    }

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
    fn run_payload(self) -> serde_json::Value {
        match self.run() {
            Ok(value) => serde_json::json!({ "value": value }),
            Err(err) => serde_json::json!({ "err": err }),
        }
    }

    fn run(self) -> Result<serde_json::Value, String> {
        let io = |err: std::io::Error| err.to_string();
        Ok(match self {
            FsOp::Read { path, max_bytes } => match max_bytes {
                Some(max_bytes) => {
                    smelt_tools::fs::read_to_string_limited(path, max_bytes).map_err(io)?
                }
                None => std::fs::read_to_string(path).map_err(io)?,
            }
            .into(),
            FsOp::Stat { path } => {
                let meta = std::fs::metadata(&path).map_err(io)?;
                let kind = if meta.is_file() {
                    "file"
                } else if meta.is_dir() {
                    "dir"
                } else {
                    "other"
                };
                let mtime_ms = meta
                    .modified()
                    .map(smelt_tools::fs::system_time_ms)
                    .map_err(io)?;
                serde_json::json!({ "kind": kind, "size": meta.len(), "mtime_ms": mtime_ms })
            }
            FsOp::ReadDir { path } => {
                let mut entries = Vec::new();
                for entry in std::fs::read_dir(path).map_err(io)? {
                    entries.push(entry.map_err(io)?.path().to_string_lossy().into_owned());
                }
                entries.into()
            }
            FsOp::Glob {
                pattern,
                path,
                max,
                max_scanned,
                timeout,
                readable,
            } => {
                let mut search = smelt_tools::fs::glob_with_limits(
                    &pattern,
                    &path.to_string_lossy(),
                    max,
                    Some(max_scanned),
                    Some(timeout),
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
                std::fs::write(path, contents).map_err(io)?;
                true.into()
            }
            FsOp::Mkdir { path } => {
                std::fs::create_dir_all(path).map_err(io)?;
                true.into()
            }
            FsOp::Remove { path, recursive } => {
                let meta = std::fs::symlink_metadata(&path).map_err(io)?;
                if !meta.is_dir() {
                    std::fs::remove_file(path)
                } else if recursive {
                    std::fs::remove_dir_all(path)
                } else {
                    std::fs::remove_dir(path)
                }
                .map_err(io)?;
                true.into()
            }
            FsOp::Rename { from, to } => {
                std::fs::rename(from, to).map_err(io)?;
                true.into()
            }
            FsOp::Copy { from, to } => {
                std::fs::copy(from, to).map_err(io)?;
                true.into()
            }
        })
    }
}

fn classify_file_sample(sample: &[u8], has_more: bool) -> &'static str {
    if sample.starts_with(b"%PDF-") {
        "pdf"
    } else if smelt_llm::image::sniff_image_mime(sample).is_some() {
        "image"
    } else {
        match std::str::from_utf8(sample) {
            Ok(_) => "text",
            // A fixed-size sample may stop inside a valid multibyte character.
            Err(err) if has_more && err.error_len().is_none() => "text",
            Err(_) => "binary",
        }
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
    dir: &str,
    prefix: &str,
    insert_prefix: &str,
    limit: usize,
) -> std::io::Result<Vec<PathCompletionRow>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let include_hidden = prefix.starts_with('.');
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty()
            || (!include_hidden && name.starts_with('.'))
            || !name.starts_with(prefix)
        {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let label = if is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };
        rows.push(PathCompletionRow {
            insert_text: format!("{insert_prefix}{label}"),
            label,
            path: entry.path().to_string_lossy().into_owned(),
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

#[cfg(test)]
mod tests {
    use super::classify_file_sample;

    #[test]
    fn file_sample_split_inside_utf8_character_is_text() {
        let content = format!("{}─", "a".repeat(8191));
        let sample = &content.as_bytes()[..8192];

        assert!(std::str::from_utf8(sample).is_err());
        assert_eq!(classify_file_sample(sample, true), "text");
    }

    #[test]
    fn incomplete_utf8_at_end_of_file_is_binary() {
        assert_eq!(classify_file_sample(b"text\xe2", false), "binary");
    }

    #[test]
    fn malformed_utf8_inside_sample_is_binary() {
        assert_eq!(classify_file_sample(b"text\xffmore", true), "binary");
    }
}
