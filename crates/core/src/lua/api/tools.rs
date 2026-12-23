//! `smelt.tools` - register plugin tools and resolve their results to the engine.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::value;
use crate::lua::{LuaHandle, LuaShared, ToolHandles};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::sync::Arc;

/// Claude Code visibility and native capability ownership for a registered tool.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.tools.ClaudeCodePolicy")]
pub struct LuaClaudeCodePolicy {
    /// Set false to hide this tool from Claude Code. Custom tools are visible by default.
    pub enabled: Option<bool>,
    /// Native tool names replaced by this tool, for example `{ "Bash" }`. Replaced native tools are disabled, not merely discouraged in the prompt.
    #[lua(default)]
    pub replaces: Vec<String>,
}

/// Plugin tool definition passed to `smelt.tools.register`.
///
/// `execute` is required; the remaining hooks are optional and are
/// invoked at well-defined points during a tool turn - see the field
/// docs for each callback's contract.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.tools.ToolDef")]
pub struct LuaToolDef {
    /// Tool name; used as the engine-facing identifier.
    pub name: String,
    /// Required handler: `execute(args, ctx)` - returns the tool result, a
    /// string or `{ content, is_error?, metadata?, display_content?, attachments? }`.
    /// Each attachment is `{ modality, mime, data_url, label? }`: a `"image"` or
    /// `"pdf"` file the model sees with the result, as a base64 data URL of its
    /// MIME type. Requests leave out, with a note, an attachment the model or
    /// provider cannot take.
    /// `ctx.prepared` contains this invocation's preparation snapshot, when provided.
    pub execute: mlua::Function,
    /// Human-readable description shown to the model.
    #[lua(default)]
    pub description: String,
    /// JSON-schema parameters table passed through to the model.
    pub parameters: Option<mlua::Table>,
    /// What a call may change: `"read"`, `"write"` (the default), `"full"`,
    /// or `access(args, mode) -> smelt.permissions.Access` when it depends on
    /// the arguments. A call needs the highest access of its `paths` (see
    /// `smelt.permissions.Path`); a `"write"` call with no `paths` needs
    /// `"full"`.
    pub access: Option<mlua::Value>,
    /// `paths(args, prepared) -> string[]` - the paths a `"read"` call reads, or that
    /// any other call changes. Relative paths resolve against the project cwd.
    /// `prepared` is the invocation's preparation snapshot, or nil if unavailable.
    pub paths: Option<mlua::Function>,
    /// Agent modes the tool is available in; nil means all modes.
    pub modes: Option<mlua::Table>,
    /// `"concurrent"` (default) or `"sequential"`.
    pub execution_mode: Option<String>,
    /// `summary(args) -> string | styled_lines | nil` - styled label
    /// rendered in the transcript header AND confirm dialog body header.
    /// Plain string is auto-wrapped as one plain span; the styled-lines
    /// form is `{ { { text, syntax?, selectable?, title_suffix?, style? }, ... }, ... }` - same span
    /// shape as `buf:styled` plus optional `selectable = false` for chrome text and
    /// `title_suffix = true` for metadata rendered after the live tool timer.
    pub summary: Option<mlua::Function>,
    /// `prepare(args) -> table?` - yielding, read-only preparation for this invocation.
    /// The returned snapshot is passed to preflight and preview callbacks. Use async
    /// APIs for file I/O; rendering callbacks must only format prepared data.
    /// A sequential tool can return `workspace_change = "attach"` or `"detach"`
    /// to request one membership change at its single declared write path.
    pub prepare: Option<mlua::Function>,
    /// `preflight(args, prepared) -> string?` - yielding validation hook; return an
    /// error string to reject execution. Errors and timeouts fail closed.
    pub preflight: Option<mlua::Function>,
    /// `preview(args, prepared) -> smelt.layout` - pure pre-execute preview render.
    /// The confirm dialog renders the invocation's prepared snapshot without I/O.
    pub preview: Option<mlua::Function>,
    /// `preview_output(args, prepared) -> { content, is_error?, metadata?, display_content? }|nil` -
    /// immutable pending transcript output derived from final streamed arguments before execution.
    /// Growing display payloads belong in `display_content`, not JSON metadata.
    pub preview_output: Option<mlua::Function>,
    /// `draft_preview(args, ctx, block, opts) -> smelt.layout|nil` - best-effort
    /// renderer for streamed partial arguments in the transcript.
    pub draft_preview: Option<mlua::Function>,
    /// Outer watchdog deadline for this tool's coroutine, in milliseconds.
    /// This is separate from any timeout the tool implements internally.
    pub watchdog_timeout_ms: Option<u64>,
    /// Maximum watchdog deadline accepted from tool arguments, in milliseconds.
    pub watchdog_max_timeout_ms: Option<u64>,
    /// Tool argument that controls the watchdog deadline. Defaults to `timeout_ms`.
    pub watchdog_timeout_arg: Option<String>,
    /// Multiplier that converts `watchdog_timeout_arg` values to milliseconds.
    /// Use `1000` for second-based arguments.
    pub watchdog_timeout_arg_scale_ms: Option<u64>,
    /// Extra time added when a tool argument sets the watchdog deadline, in milliseconds.
    pub watchdog_grace_ms: Option<u64>,
    /// Whether the tool is available when running headless. Defaults to true.
    /// Set to false for tools that require a UI surface (dialogs, menus,
    /// managed worktree creation, cwd switching).
    #[lua(default)]
    pub headless: Option<bool>,
    /// Replace a core tool of the same name.
    #[lua(rename = "override", default)]
    pub override_core: bool,
    /// Claude Code backend policy. Bundled file/shell/search tools are hidden by default; use `replaces` to choose one owner for a native capability. Other backends are unaffected.
    pub claude_code: Option<LuaClaudeCodePolicy>,
}

fn tool_parameters_json(lua: &Lua, params: &mlua::Table) -> LuaResult<serde_json::Value> {
    let mut json = value::table_to_json(lua, params)?;
    reorder_schema_properties(&mut json);
    Ok(json)
}

fn reorder_schema_properties(value: &mut serde_json::Value) {
    let serde_json::Value::Object(obj) = value else {
        return;
    };

    for child in obj.values_mut() {
        reorder_schema_properties(child);
    }

    let required: Vec<String> = obj
        .get("required")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if required.is_empty() {
        return;
    }

    let Some(properties) = obj
        .get_mut("properties")
        .and_then(|value| value.as_object_mut())
    else {
        return;
    };

    let mut ordered = serde_json::Map::new();
    for name in required {
        if let Some(value) = properties.remove(&name) {
            ordered.insert(name, value);
        }
    }
    for (name, value) in std::mem::take(properties) {
        ordered.insert(name, value);
    }
    *properties = ordered;
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "tools",
        "Register, patch, call, and list plugin tools for the engine.",
        Tier::Host,
    )?;
    {
        let s = shared.clone();
        m.fn_(
            "register",
            "Register a plugin tool. See [`smelt.tools.ToolDef`](types.md#smelttoolstooldef) for every supported field; only `name` and `execute` are required. Returns a `Reg` whose `:remove()` unregisters the tool.",
            &["def"],
            move |lua, def: LuaToolDef| -> LuaResult<LuaReg> {
                let name = def.name;
                let execute_handle = LuaHandle::from_func(lua, def.execute)?;

                let access = match def.access {
                    None => mlua::Value::String(lua.create_string("write")?),
                    Some(mlua::Value::String(access))
                        if matches!(access.to_str()?.as_ref(), "read" | "write" | "full") =>
                    {
                        mlua::Value::String(access)
                    }
                    Some(access @ mlua::Value::Function(_)) => access,
                    Some(_) => {
                        return Err(LuaError::RuntimeError(format!(
                            "tool `{name}`: access must be \"read\", \"write\", \"full\" or a function"
                        )))
                    }
                };

                let stash = |f: mlua::Function| -> LuaResult<LuaHandle> {
                    LuaHandle::from_func(lua, f)
                };
                let preflight_handle = def.preflight.map(stash).transpose()?;
                let prepare_handle = def.prepare.map(stash).transpose()?;
                let preview_handle = def.preview.map(stash).transpose()?;
                let preview_output_handle = def.preview_output.map(stash).transpose()?;
                let has_draft_preview = def.draft_preview.is_some();
                let execution_mode = match def.execution_mode.as_deref() {
                    Some("sequential") => protocol::ToolExecutionMode::Sequential,
                    _ => protocol::ToolExecutionMode::Concurrent,
                };

                let meta = lua.create_table()?;
                meta.set("description", def.description)?;
                if let Some(params) = def.parameters {
                    let params_json = tool_parameters_json(lua, &params)?;
                    if let Ok(json_str) = serde_json::to_string(&params_json) {
                        meta.set("parameters_json", json_str)?;
                    }
                }
                if let Some(modes) = def.modes {
                    meta.set("modes", modes)?;
                }
                if let Some(mode_str) = def.execution_mode {
                    meta.set("execution_mode", mode_str)?;
                }
                meta.set("access", access)?;
                if let Some(paths) = def.paths {
                    meta.set("paths", paths)?;
                }
                meta.set("hook_preview", preview_handle.is_some())?;
                meta.set("hook_preview_output", preview_output_handle.is_some())?;
                meta.set("hook_draft_preview", has_draft_preview)?;
                meta.set("headless", def.headless.unwrap_or(true))?;
                meta.set("override_core", def.override_core)?;
                if let Some(policy) = def.claude_code {
                    let policy = protocol::ClaudeCodeToolPolicy { enabled: policy.enabled.unwrap_or(true), replaces: policy.replaces };
                    meta.set("claude_code_json", serde_json::to_string(&policy).map_err(mlua::Error::external)?)?;
                }
                if let Some(watchdog_timeout_ms) = def.watchdog_timeout_ms {
                    meta.set("watchdog_timeout_ms", watchdog_timeout_ms)?;
                }
                if let Some(watchdog_max_timeout_ms) = def.watchdog_max_timeout_ms {
                    meta.set("watchdog_max_timeout_ms", watchdog_max_timeout_ms)?;
                }
                if let Some(watchdog_timeout_arg) = def.watchdog_timeout_arg {
                    meta.set("watchdog_timeout_arg", watchdog_timeout_arg)?;
                }
                if let Some(watchdog_timeout_arg_scale_ms) = def.watchdog_timeout_arg_scale_ms {
                    meta.set(
                        "watchdog_timeout_arg_scale_ms",
                        watchdog_timeout_arg_scale_ms,
                    )?;
                }
                if let Some(watchdog_grace_ms) = def.watchdog_grace_ms {
                    meta.set("watchdog_grace_ms", watchdog_grace_ms)?;
                }
                if let Some(summary) = def.summary {
                    meta.set("summary", summary)?;
                }
                lua.set_named_registry_value(&format!("__pt_meta_{name}"), meta)?;

                if let Ok(mut map) = s.tools.lock() {
                    map.insert(
                        name.clone(),
                        ToolHandles {
                            execute: execute_handle,
                            execution_mode,
                            preflight: preflight_handle,
                            prepare: prepare_handle,
                            preview: preview_handle,
                            preview_output: preview_output_handle,
                        },
                    );
                }
                let s_for_reg = s.clone();
                Ok(LuaReg::new(move || {
                    s_for_reg
                        .tools
                        .lock()
                        .map(|mut m| m.remove(&name).is_some())
                        .unwrap_or(false)
                }))
            },
        )?;
    }
    {
        m.fn_(
            "patch",
            "Patch metadata for an already-registered tool without replacing its handler. Supports `description` and `parameters`. Returns a `Reg` whose `:remove()` restores the previous metadata.",
            &["name", "patch"],
            move |lua, (name, patch): (String, mlua::Table)| -> LuaResult<LuaReg> {
                let key = format!("__pt_meta_{name}");
                let meta = lua.named_registry_value::<mlua::Table>(&key).map_err(|_| {
                    LuaError::RuntimeError(format!("tools.patch: no registered tool named `{name}`"))
                })?;

                let old_description: Option<String> = meta.get("description").ok();
                let old_parameters_json: Option<String> = meta
                    .get::<mlua::LuaString>("parameters_json")
                    .ok()
                    .map(|s| s.to_string_lossy().to_string());

                if let Ok(Some(description)) = patch.get::<Option<String>>("description") {
                    meta.set("description", description)?;
                }
                if let Ok(Some(parameters)) = patch.get::<Option<mlua::Table>>("parameters") {
                    let parameters = tool_parameters_json(lua, &parameters)?;
                    if let Ok(json_str) = serde_json::to_string(&parameters) {
                        meta.set("parameters_json", json_str)?;
                    }
                }

                let lua = lua.weak();
                Ok(LuaReg::new(move || {
                    let Some(lua) = lua.try_upgrade() else {
                        return false;
                    };
                    let Ok(meta) = lua.named_registry_value::<mlua::Table>(&key) else {
                        return false;
                    };
                    match old_description {
                        Some(description) => {
                            let _ = meta.set("description", description);
                        }
                        None => {
                            let _ = meta.set("description", mlua::Value::Nil);
                        }
                    }
                    match old_parameters_json {
                        Some(parameters_json) => {
                            let _ = meta.set("parameters_json", parameters_json);
                        }
                        None => {
                            let _ = meta.set("parameters_json", mlua::Value::Nil);
                        }
                    }
                    true
                }))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "list",
            "Return the names of every registered plugin tool, sorted.",
            &[],
            move |lua, ()| -> LuaResult<mlua::Table> {
                let mut names: Vec<String> = s
                    .tools
                    .lock()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                names.sort();
                let table = lua.create_table()?;
                for (i, name) in names.iter().enumerate() {
                    table.set(i + 1, name.as_str())?;
                }
                Ok(table)
            },
        )?;
    }
    let summary_context = Arc::clone(shared);
    m.fn_(
        "default_summary",
        "Best-effort one-liner summary of a tool call's arguments. Picks a sensible field from `args` in priority order: `questions` (returns `\"N question(s)\"`), `pattern` (optionally suffixed with ` in <display path>`), then the first non-empty `command | file_path | notebook_path | path | url | query | name | id`. Returns `\"\"` if nothing matches. Used as the default `summary` field on tools registered via `smelt.tools.register`.",
        &["args"],
        move |_, args: Option<mlua::Table>| -> LuaResult<String> {
            let Some(args) = args else { return Ok(String::new()) };
            if let Ok(Some(questions)) = args.get::<Option<mlua::Table>>("questions") {
                let n = questions.raw_len();
                if n > 0 {
                    let suffix = if n == 1 { "" } else { "s" };
                    return Ok(format!("{n} question{suffix}"));
                }
            }
            let display_path = |path: &str| {
                smelt_tools::path_display::display_path_from(
                    path,
                    &summary_context.evaluation_cwd(),
                    &summary_context.runtime_home(),
                )
            };
            if let Ok(Some(pattern)) = args.get::<Option<String>>("pattern") {
                if !pattern.is_empty() {
                    if let Ok(Some(path)) = args.get::<Option<String>>("path") {
                        if !path.is_empty() && path != "." {
                            return Ok(format!("{pattern} in {}", display_path(&path)));
                        }
                    }
                    return Ok(pattern);
                }
            }
            for key in ["command", "file_path", "notebook_path", "path", "url", "query", "name", "id"] {
                if let Ok(Some(value)) = args.get::<Option<String>>(key) {
                    if value.is_empty() {
                        continue;
                    }
                    if matches!(key, "file_path" | "notebook_path" | "path") {
                        return Ok(display_path(&value));
                    }
                    return Ok(value);
                }
            }
            Ok(String::new())
        },
    )?;
    register_builtins(&m, shared)?;
    let sink = shared.resume_sink();
    m.private_live_only_fn(
        "__send_call",
        &["request_id", "tool_name", "args"],
        move |lua, (request_id, tool_name, args): (u64, String, mlua::Table)| -> LuaResult<()> {
            if crate::lua::current_tool_invocation().is_none() {
                return Err(mlua::Error::external(
                    "tools.call: no active tool invocation",
                ));
            }
            let args = serde_json::to_value(value::table_to_object(lua, &args)?)
                .map_err(mlua::Error::external)?;
            let mcp = crate::host::with_core(|core| core.mcp.clone())?;
            let cancel = crate::lua::current_task_cancel().unwrap_or_default();
            sink.clone().spawn_resolve(request_id, async move {
                let result = match mcp {
                    Some(mcp) => cancel
                        .run_until_cancelled(mcp.call(&tool_name, args))
                        .await
                        .unwrap_or_else(|| Err("cancelled".into())),
                    None => Err(format!("tool not found: {tool_name}")),
                };
                let (content, is_error) = match result {
                    Ok(output) => (output.text, false),
                    Err(error) => (error, true),
                };
                serde_json::json!({ "content": content, "is_error": is_error })
            });
            Ok(())
        },
    )?;
    Ok(())
}

/// The private half of `smelt.tools.builtin`: what a built-in Rust tool
/// declares, and its preparation and calls run off the main thread.
fn register_builtins(m: &LuaMod, shared: &Arc<LuaShared>) -> LuaResult<()> {
    m.private_fn(
        "__builtin",
        &["name"],
        |lua, name: String| -> LuaResult<Option<mlua::Table>> {
            let Some(tool) = smelt_tools::builtin::get(&name) else {
                return Ok(None);
            };
            let spec = lua.create_table()?;
            spec.set("name", tool.name())?;
            spec.set("description", tool.description())?;
            spec.set("parameters", value::from_json(lua, &tool.parameters())?)?;
            spec.set(
                "execution_mode",
                match tool.execution() {
                    protocol::ToolExecutionMode::Concurrent => "concurrent",
                    protocol::ToolExecutionMode::Sequential => "sequential",
                },
            )?;
            spec.set("prepares", tool.prepares())?;
            Ok(Some(spec))
        },
    )?;
    m.private_fn(
        "__builtin_access",
        &["name", "args"],
        |lua, (name, args): (String, mlua::Table)| -> LuaResult<&'static str> {
            let tool = builtin(&name)?;
            Ok(tool.access(&value::table_to_object(lua, &args)?).as_str())
        },
    )?;
    m.private_fn(
        "__builtin_paths",
        &["name", "args"],
        |lua, (name, args): (String, mlua::Table)| -> LuaResult<Vec<String>> {
            let tool = builtin(&name)?;
            Ok(tool.paths(&value::table_to_object(lua, &args)?))
        },
    )?;
    let s = Arc::clone(shared);
    m.private_live_only_fn(
        "__start_builtin_prepare",
        &["task_id", "name", "args"],
        move |lua, (task_id, name, args): (u64, String, mlua::Table)| -> LuaResult<()> {
            let tool = builtin(&name)?;
            let args = value::table_to_object(lua, &args)?;
            let cx = builtin_context(&s, None, None)?;
            s.resume_sink().spawn_resolve(task_id, async move {
                tool.prepare(&args, &cx)
                    .await
                    .unwrap_or_else(|err| serde_json::json!({ "err": err }))
            });
            Ok(())
        },
    )?;
    let s = Arc::clone(shared);
    m.private_live_only_fn(
        "__start_builtin_call",
        &["task_id", "name", "args", "prepared", "call_id"],
        move |lua,
              (task_id, name, args, prepared, call_id): (
            u64,
            String,
            mlua::Table,
            mlua::Value,
            Option<String>,
        )|
              -> LuaResult<()> {
            let tool = builtin(&name)?;
            let args = value::table_to_object(lua, &args)?;
            let prepared = match prepared {
                mlua::Value::Nil => None,
                prepared => Some(value::to_json(lua, &prepared)?),
            };
            let cx = builtin_context(&s, prepared, call_id)?;
            s.resume_sink().spawn_resolve(task_id, async move {
                outcome_json(tool.call(&args, &cx).await)
            });
            Ok(())
        },
    )?;
    Ok(())
}

fn builtin(name: &str) -> LuaResult<Arc<dyn smelt_tools::Tool>> {
    smelt_tools::builtin::get(name)
        .ok_or_else(|| LuaError::external(format!("no built-in tool named `{name}`")))
}

/// Where a built-in tool call runs: the project and session, and inside a
/// tool call, what the call may touch. `call_id` names the live tool call
/// that shows the output of the call as it runs and waits for its command.
fn builtin_context(
    shared: &LuaShared,
    prepared: Option<serde_json::Value>,
    call_id: Option<String>,
) -> LuaResult<smelt_tools::Context> {
    let mut env = smelt_tools::Env::in_workspace(shared.evaluation_cwd(), shared.workspace());
    env.shell = super::process::configured_shell();
    env.file_rules = Arc::clone(&crate::lua::shared::lock(&shared.file_rules).agent);
    // Outside a session nothing remembers reads, so edits are refused, and
    // background jobs end with the call.
    let session = crate::host::try_with_core(|core| {
        (
            core.files.clone(),
            core.jobs.clone(),
            Arc::clone(&core.clock),
            core.engine.injector(),
        )
    });
    let injector = session.map(|(files, jobs, clock, injector)| {
        env.files = files;
        env.jobs = jobs;
        env.clock = clock;
        injector
    });
    let mut cx = smelt_tools::Context::new(env);
    cx.prepared = prepared;
    cx.confinement = super::sandbox::CallConfinement::current(shared)?
        .map(|call| Arc::new(call) as Arc<dyn smelt_tools::Confinement>);
    if let Some(cancel) = crate::lua::current_task_cancel() {
        cx.cancel = cancel;
    }
    cx.call_id = call_id.clone();
    let invocation = crate::lua::current_tool_invocation();
    if let (Some(injector), Some(invocation), Some(call_id)) = (injector, invocation, call_id) {
        cx.output = Some(Arc::new(move |line| {
            injector.inject_tool_output(invocation.invocation_id, call_id.clone(), line);
        }));
    }
    Ok(cx)
}

/// `outcome` as the table a Lua tool returns.
fn outcome_json(outcome: protocol::ToolOutcome) -> serde_json::Value {
    let display_content: serde_json::Map<String, serde_json::Value> = outcome
        .display_content
        .iter()
        .map(|field| (field.name.clone(), field.content.as_str().into()))
        .collect();
    let attachments: Vec<serde_json::Value> = outcome
        .attachments
        .iter()
        .map(|attachment| {
            serde_json::json!({
                "modality": attachment.modality().as_str(),
                "mime": attachment.mime(),
                "data_url": attachment.data_url(),
                "label": attachment.label(),
            })
        })
        .collect();
    serde_json::json!({
        "content": outcome.content,
        "is_error": outcome.is_error,
        "metadata": outcome.metadata,
        "display_content": display_content,
        "attachments": attachments,
    })
}
