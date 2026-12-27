//! `smelt.tools` - register plugin tools and resolve their results to the engine.

use super::permissions::LuaAccess;
use crate::lua::doc::Tier;
use crate::lua::lua_type::{LuaType, LuaTypeTuple};
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::shared::lock;
use crate::lua::value;
use crate::lua::{LuaHandle, LuaShared, RegisteredTool, ToolAccess, ToolWatchdog};
use lua_doc_derive::{LuaAlias, LuaOpts};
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

/// Whether calls of a tool may run while other calls of the same turn do.
#[derive(Clone, Copy, Debug, Default, LuaAlias)]
#[lua(
    name = "smelt.tools.ExecutionMode",
    mirror = "protocol::ToolExecutionMode"
)]
pub enum LuaExecutionMode {
    #[default]
    Concurrent,
    Sequential,
}

/// The deadline after which smelt cancels a tool call. Separate from any
/// timeout the tool implements itself.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.tools.Watchdog")]
pub struct LuaToolWatchdog {
    /// Deadline of a call that does not set its own, in milliseconds. Default: 30000. Zero waits forever.
    pub timeout_ms: Option<u64>,
    /// Longest deadline a call may set, in milliseconds. Default: 600000.
    pub max_ms: Option<u64>,
    /// Tool argument that sets the deadline. Default: `"timeout_ms"`.
    pub arg: Option<String>,
    /// Milliseconds per unit of `arg`: `1000` when it is in seconds. Default: 1.
    pub arg_scale_ms: Option<u64>,
    /// Extra time added to every deadline, so the tool's own timeout ends the call first.
    pub grace_ms: Option<u64>,
}

/// What a call may change: a level, or a function that works it out.
#[derive(Debug)]
pub enum LuaToolAccess {
    Fixed(LuaAccess),
    Declared(mlua::Function),
}

impl LuaType for LuaToolAccess {
    fn lua_type() -> String {
        let access = LuaAccess::lua_type();
        let mode = super::mode::LuaMode::lua_type();
        format!("{access}|fun(args: table, mode: {mode}): {access}")
    }
}

impl FromLua for LuaToolAccess {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        match value {
            LuaValue::Function(declare) => Ok(Self::Declared(declare)),
            value => LuaAccess::from_lua(value, lua).map(Self::Fixed),
        }
    }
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
    pub access: Option<LuaToolAccess>,
    /// `paths(args, prepared) -> string[]` - the paths a `"read"` call reads, or that
    /// any other call changes. Relative paths resolve against the project cwd.
    /// `prepared` is the invocation's preparation snapshot, or nil if unavailable.
    pub paths: Option<mlua::Function>,
    /// Agent modes the tool is available in; nil means all modes.
    pub modes: Option<Vec<String>>,
    /// Default: `"concurrent"`.
    pub execution_mode: Option<LuaExecutionMode>,
    /// `summary(args) -> string | styled_lines | nil` - styled label
    /// rendered in the transcript header AND confirm dialog body header.
    /// Plain string is auto-wrapped as one plain span; the styled-lines
    /// form is `{ { { text, syntax?, selectable?, title_suffix?, style? }, ... }, ... }` - same span
    /// shape as `smelt.layout.runs` plus optional `selectable = false` for chrome text and
    /// `title_suffix = true` for metadata rendered after the live tool timer.
    /// Default: `smelt.tools.default_summary`.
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
    /// `draft_error(args) -> string?` - why `preflight` will reject the call
    /// that the model still streams, from the arguments that arrived whole. The
    /// transcript shows it in place of the draft body.
    pub draft_error: Option<mlua::Function>,
    /// `preview(args, prepared) -> smelt.layout` - pure pre-execute preview render.
    /// The confirm dialog renders the invocation's prepared snapshot without I/O.
    pub preview: Option<mlua::Function>,
    /// `preview_output(args, prepared) -> { content, is_error?, metadata?, display_content? }|nil` -
    /// immutable pending transcript output derived from final streamed arguments before execution.
    /// Growing display payloads belong in `display_content`, not JSON metadata.
    pub preview_output: Option<mlua::Function>,
    /// Deadline after which smelt cancels a call.
    pub watchdog: Option<LuaToolWatchdog>,
    /// Whether the tool is available when running headless. Defaults to true.
    /// Set to false for tools that require a UI surface (dialogs, menus,
    /// managed worktree creation, cwd switching).
    #[lua(default)]
    pub headless: Option<bool>,
    /// Whether the tool waits for the user's answer. The model does not get it
    /// in an `unattended` session. Defaults to false.
    #[lua(default)]
    pub asks: Option<bool>,
    /// Claude Code backend policy. Bundled file/shell/search tools are hidden by default; use `replaces` to choose one owner for a native capability. Other backends are unaffected.
    pub claude_code: Option<LuaClaudeCodePolicy>,
}

/// A definition as Lua wrote it, checked against [`LuaToolDef`].
struct ToolDefTable {
    table: mlua::Table,
    def: LuaToolDef,
}

impl FromLua for ToolDefTable {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        let table = mlua::Table::from_lua(value.clone(), lua)?;
        let def = LuaToolDef::from_lua(value, lua)?;
        Ok(Self { table, def })
    }
}

impl LuaTypeTuple for ToolDefTable {
    const ARITY: usize = 1;
    fn lua_param_list(param_names: &[&'static str]) -> String {
        LuaToolDef::lua_param_list(param_names)
    }
}

/// The definition of a registered tool, ready to register again.
struct RegisteredToolDef(mlua::Table);

impl LuaType for RegisteredToolDef {
    fn lua_type() -> String {
        LuaToolDef::lua_type()
    }
}

impl IntoLua for RegisteredToolDef {
    fn into_lua(self, _: &Lua) -> LuaResult<LuaValue> {
        Ok(LuaValue::Table(self.0))
    }
}

fn shallow_copy(lua: &Lua, table: &mlua::Table) -> LuaResult<mlua::Table> {
    let copy = lua.create_table()?;
    table.for_each(|key: LuaValue, value: LuaValue| copy.raw_set(key, value))?;
    Ok(copy)
}

fn registered_tool(lua: &Lua, source: ToolDefTable) -> LuaResult<RegisteredTool> {
    let ToolDefTable { table, def } = source;
    let name = def.name;
    let stash = |f: Option<mlua::Function>| -> LuaResult<Option<LuaHandle>> {
        f.map(|f| LuaHandle::from_func(lua, f)).transpose()
    };
    let modes = def
        .modes
        .map(|modes| {
            modes
                .iter()
                .map(|mode| {
                    protocol::AgentMode::parse(mode).ok_or_else(|| {
                        LuaError::RuntimeError(format!("tool `{name}`: invalid mode name `{mode}`"))
                    })
                })
                .collect::<LuaResult<Vec<_>>>()
        })
        .transpose()?;
    let mut parameters = match &def.parameters {
        Some(parameters) => value::table_to_json(lua, parameters)?,
        None => serde_json::json!({ "type": "object", "properties": {} }),
    };
    reorder_schema_properties(&mut parameters);
    let access = match def.access {
        None => ToolAccess::Fixed(crate::permissions::Access::Write),
        Some(LuaToolAccess::Fixed(access)) => ToolAccess::Fixed(access.into()),
        Some(LuaToolAccess::Declared(declare)) => {
            ToolAccess::Declared(LuaHandle::from_func(lua, declare)?)
        }
    };
    let watchdog = def.watchdog.map_or_else(ToolWatchdog::default, |watchdog| {
        let default = ToolWatchdog::default();
        ToolWatchdog {
            timeout_ms: watchdog.timeout_ms.unwrap_or(default.timeout_ms),
            max_ms: watchdog.max_ms.unwrap_or(default.max_ms),
            arg: watchdog.arg.unwrap_or(default.arg),
            arg_scale_ms: watchdog.arg_scale_ms.unwrap_or(default.arg_scale_ms),
            grace_ms: watchdog.grace_ms.unwrap_or(default.grace_ms),
        }
    });
    Ok(RegisteredTool {
        definition: LuaHandle::new(lua, shallow_copy(lua, &table)?)?,
        spec: protocol::ToolDef {
            name,
            description: def.description,
            parameters,
            modes,
            execution_mode: def.execution_mode.unwrap_or_default().into(),
            headless: def.headless.unwrap_or(true),
            asks: def.asks.unwrap_or(false),
            claude_code: def
                .claude_code
                .map(|policy| protocol::ClaudeCodeToolPolicy {
                    enabled: policy.enabled.unwrap_or(true),
                    replaces: policy.replaces,
                }),
        },
        access,
        watchdog,
        execute: LuaHandle::from_func(lua, def.execute)?,
        paths: stash(def.paths)?,
        summary: stash(def.summary)?,
        prepare: stash(def.prepare)?,
        preflight: stash(def.preflight)?,
        draft_error: stash(def.draft_error)?,
        preview: stash(def.preview)?,
        preview_output: stash(def.preview_output)?,
    })
}

/// One line that tells what a call with `args` works on.
pub(crate) fn default_summary(shared: &LuaShared, args: &mlua::Table) -> String {
    if let Ok(Some(questions)) = args.get::<Option<mlua::Table>>("questions") {
        let n = questions.raw_len();
        if n > 0 {
            let suffix = if n == 1 { "" } else { "s" };
            return format!("{n} question{suffix}");
        }
    }
    let field = |key: &str| {
        args.get::<Option<String>>(key)
            .ok()
            .flatten()
            .filter(|value| !value.is_empty())
    };
    let display_path = |path: &str| {
        smelt_tools::path_display::display_path_from(
            path,
            &shared.evaluation_cwd(),
            &shared.runtime_home(),
        )
    };
    if let Some(pattern) = field("pattern") {
        return match field("path").filter(|path| path != ".") {
            Some(path) => format!("{pattern} in {}", display_path(&path)),
            None => pattern,
        };
    }
    for key in [
        "command",
        "file_path",
        "notebook_path",
        "path",
        "url",
        "query",
        "name",
        "id",
    ] {
        if let Some(value) = field(key) {
            return match key {
                "file_path" | "notebook_path" | "path" => display_path(&value),
                _ => value,
            };
        }
    }
    String::new()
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
        "Register, call, and list tools for the model.",
        Tier::Host,
    )?;
    {
        let s = shared.clone();
        m.fn_(
            "register",
            "Register a tool. See [`smelt.tools.ToolDef`](tools.md#smelttoolstooldef) for every supported field; only `name` and `execute` are required. Registering an existing name replaces that tool, built-in or not, until the returned `Reg` is removed.",
            &["def"],
            move |lua, source: ToolDefTable| -> LuaResult<LuaReg> {
                let tool = registered_tool(lua, source)?;
                let name = tool.spec.name.clone();
                let token = lock(&s.tools).register(name.clone(), tool);
                let s = s.clone();
                Ok(LuaReg::new(move || lock(&s.tools).remove(&name, token)))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "get",
            "Return a copy of the definition of registered tool `name`, or nil. Change the copy and pass it to `smelt.tools.register` to adjust or wrap the tool.",
            &["name"],
            move |lua, name: String| -> LuaResult<Option<RegisteredToolDef>> {
                let definition = lock(&s.tools)
                    .get(&name)
                    .map(|tool| lua.registry_value::<mlua::Table>(&tool.definition.key))
                    .transpose()?;
                definition
                    .map(|definition| shallow_copy(lua, &definition).map(RegisteredToolDef))
                    .transpose()
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "list",
            "Return the names of every registered tool, sorted.",
            &[],
            move |_, ()| -> LuaResult<Vec<String>> {
                let mut names: Vec<String> = lock(&s.tools).names().map(str::to_string).collect();
                names.sort();
                Ok(names)
            },
        )?;
    }
    let summary_context = Arc::clone(shared);
    m.fn_(
        "default_summary",
        "One line that tells what a tool call works on. Picks a field from `args` in priority order: `questions` (returns `\"N question(s)\"`), `pattern` (with ` in <display path>` when there is a `path`), then the first non-empty `command | file_path | notebook_path | path | url | query | name | id`. Returns `\"\"` if nothing matches. Tools registered without a `summary` use it.",
        &["args"],
        move |_, args: Option<mlua::Table>| -> LuaResult<String> {
            Ok(args.map_or_else(String::new, |args| default_summary(&summary_context, &args)))
        },
    )?;
    m.live_only_fn(
        "set_display_state",
        "Set what a tool call shows besides its result, for its renderer to read as `block.display_state`. `invocation_id` is the `ctx.invocation_id` that `execute` got; unlike a call ID, it never repeats. The state can change at any time, also while the call runs and after it returned, such as for work it left in the background. Every UI gets it at once. It is saved the next time the session saves, such as at the end of a turn, so a crash can lose the latest one. `value` is plain data within the limits of `metadata`; nil clears it. Returns false when the session no longer has the call at hand.",
        &["invocation_id", "value"],
        |lua, (invocation, state): (u64, mlua::Value)| -> LuaResult<bool> {
            let state = match state {
                mlua::Value::Nil => None,
                state => Some(value::tool_metadata(lua, &state, &[]).map_err(LuaError::external)?),
            };
            let invocation = protocol::InvocationId::new(invocation);
            crate::host::with_running_session(|session| {
                session.set_display_state(invocation, state)
            })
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
            let mcp = crate::host::with_session_core(|core| core.mcp.clone())?;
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

/// The private half of `__smelt_internal.tools.native`: what a built-in Rust tool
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
        &["task_id", "name", "args", "prepared", "call_id", "sessions"],
        move |lua,
              (task_id, name, args, prepared, call_id, sessions): (
            u64,
            String,
            mlua::Table,
            mlua::Value,
            Option<String>,
            Option<mlua::Table>,
        )|
              -> LuaResult<()> {
            let tool = builtin(&name)?;
            let args = value::table_to_object(lua, &args)?;
            let prepared = match prepared {
                mlua::Value::Nil => None,
                prepared => Some(value::to_json(lua, &prepared)?),
            };
            let mut cx = builtin_context(&s, prepared, call_id)?;
            if let Some(allowance) = sessions {
                let allowance = value::table_to_json(lua, &allowance)?;
                admit(&s, &mut cx.env.shell, allowance)?;
            }
            s.resume_sink().spawn_resolve(task_id, async move {
                outcome_json(tool.call(&args, &cx).await)
            });
            Ok(())
        },
    )?;
    Ok(())
}

/// Let the command that `shell` runs start sessions, as far as `allowance` goes.
#[cfg(unix)]
fn admit(
    shared: &LuaShared,
    shell: &mut smelt_tools::process::ShellSpec,
    allowance: serde_json::Value,
) -> LuaResult<()> {
    let allowance = serde_json::from_value(allowance).map_err(LuaError::external)?;
    let starter = crate::starter::Starter::current(shared)?;
    let pass = crate::host::with_session_core(|core| {
        let door = core.session_control.door();
        door.map(|door| door.admit(starter, allowance))
    })?
    .ok_or_else(|| LuaError::runtime("this session has no socket for its commands"))?;
    shell.env.extend(pass.env());
    shell.lease = Some(Arc::new(pass));
    Ok(())
}

#[cfg(not(unix))]
fn admit(
    _: &LuaShared,
    _: &mut smelt_tools::process::ShellSpec,
    _: serde_json::Value,
) -> LuaResult<()> {
    Err(LuaError::runtime("starting sessions requires Unix"))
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
    let session = crate::host::try_with_session_core(|core| {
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
