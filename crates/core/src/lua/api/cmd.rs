//! `smelt.cmd` - register, list and schedule slash commands.

use crate::lua::doc::Tier;
use crate::lua::lua_type::LuaCallback;
use crate::lua::module::LuaMod;
use crate::lua::reg::LuaReg;
use crate::lua::{CommandBusyBehavior, LuaHandle, LuaShared, RegisteredCommand};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::sync::Arc;

/// Options accepted by `smelt.cmd.register`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.cmd.RegisterOpts")]
pub struct LuaCmdRegisterOpts {
    /// Human-readable description shown in `/help` and the slash-command picker.
    pub desc: Option<String>,
    /// Positional argument labels used for help text and completion hints.
    /// Defaults to the usage of `spec`.
    #[lua(default)]
    pub args: Vec<String>,
    /// How the command reads its arguments, the table `smelt.cli.register_command`
    /// takes. Its `name` is ignored, so one spec serves every alias. The parser
    /// populates `ctx.args`, `ctx.flags` and `ctx.rest` before the handler runs.
    pub spec: Option<super::cli::LuaCommandSpec>,
    /// Path completion by 1-based position, or `rest` after `--`. Each entry is
    /// `file`, `dir`, `path` (both), or a function `(query, limit, args)` returning
    /// `{ items, searching?, scanning? }`. Requires `spec`.
    pub complete: Option<mlua::Table>,
    /// Return live argument labels for this command's hint. Overrides `args`;
    /// errors or invalid results fall back to `args`.
    pub args_fn: Option<LuaCallback<(), Vec<String>>>,
    /// Busy behavior during a turn: `run` (default), `reject`, `queue_request`, or `queue_command`. Only terminal input queues. Lua and control calls require `run`.
    pub busy: Option<String>,
    /// Synchronously choose busy behavior from the trailing terminal text or first programmatic word.
    /// Returning nil uses `busy`; errors or invalid results reject the command.
    pub busy_fn: Option<LuaCallback<Option<String>, Option<String>>>,
    /// Allow execution without a terminal UI. Defaults to false.
    pub headless: Option<bool>,
    /// Allow a local controller to invoke this handler. Defaults to false. Only expose trusted actions.
    pub control: Option<bool>,
    /// If true, the command may run before the runtime has finished bootstrapping. Defaults to `false`.
    pub startup_ok: Option<bool>,
    /// If true, the command is hidden from `/help` and the picker (still callable). Defaults to `false`.
    pub hidden: Option<bool>,
    /// If true, replace an existing command with the same name. Defaults to `false`.
    #[lua(rename = "override", default)]
    pub override_existing: bool,
}

fn completion_providers(
    lua: &Lua,
    providers: mlua::Table,
    spec: Option<&crate::lua::command_line::CommandSpec>,
) -> LuaResult<LuaHandle> {
    let Some(spec) = spec else {
        return Err(LuaError::RuntimeError(
            "cmd.register: complete requires spec".into(),
        ));
    };
    let entries = lua.create_table()?;
    for pair in providers.pairs::<LuaValue, LuaValue>() {
        let (key, provider) = pair?;
        let valid = match &key {
            LuaValue::Integer(i) => *i > 0 && spec.args.is_some() && (!spec.raw || *i == 1),
            LuaValue::String(s) => s == "rest" && spec.rest.is_some(),
            _ => false,
        };
        if !valid {
            return Err(LuaError::RuntimeError(
                "cmd.register: complete needs an argument position or declared rest".into(),
            ));
        }
        if !provider.is_function()
            && !matches!(&provider, LuaValue::String(s) if s == "file" || s == "dir" || s == "path")
        {
            return Err(LuaError::RuntimeError(
                "cmd.register: expected file, dir, path or a completion function".into(),
            ));
        }
        entries.raw_set(key, provider)?;
    }
    LuaHandle::new(lua, entries)
}

/// Arguments of a registered command.
#[derive(LuaOpts)]
#[lua(name = "smelt.cmd.Context")]
#[allow(dead_code)]
struct Context {
    /// Registered name without a slash.
    name: String,
    /// Original trailing text for terminal input only.
    text: Option<String>,
    /// Parsed operands. Without a spec, terminal text is one argument and machine words are unchanged.
    args: Vec<String>,
    /// Values of declared flags, keyed by name.
    flags: std::collections::BTreeMap<String, mlua::Value>,
    /// Arguments following `--` when the spec declares `rest`.
    rest: Vec<String>,
    /// Host-assigned origin: `terminal`, `lua` or `control`.
    source: String,
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "cmd",
        "Register, list and run slash commands.",
        Tier::Host,
    )?;
    let commands = shared.clone();
    m.live_only_fn(
        "run",
        "Schedule a registered command by name and optional array of argument words. Runs after this callback, retaining control restrictions. Detached work cannot request approval. Execution errors appear as notices.",
        &["name", "args?"],
        move |_, (name, args): (String, Option<Vec<String>>)| {
            if crate::lua::current_tool_invocation().is_some() {
                return Err(LuaError::runtime("tools cannot dispatch user commands"));
            }
            let controlled = crate::lua::controlled();
            let available = commands.commands.lock()
                .map_err(|_| LuaError::runtime("command registry unavailable"))?
                .get(&name)
                .is_some_and(|cmd| cmd.available(commands.frontend()) && (!controlled || cmd.control));
            if !available {
                return Err(LuaError::runtime(format!("/{name} is not available")));
            }
            let command = crate::lua::Invocation {
                name,
                args: args.unwrap_or_default(),
                controlled,
            };
            crate::host::with_session(|s| s.queue_command(command))?.map_err(LuaError::RuntimeError)
        },
    )?;
    {
        let s = shared.clone();
        m.fn_(
            "register",
            "Register `handler(ctx)` for a slash command. Names must be nonempty and contain no slash, whitespace or NUL. `opts.spec` uses the same parser as `smelt <name>`; invalid arguments fail before invocation. Raise an error to report failure. Commands are interactive and user-only by default. Set `headless` to support headless sessions and `control` to expose trusted handlers to controllers. Permission changes may suspend a controlled handler for signed approval. `opts` accepts `spec`, `complete` (path providers by argument position or `rest`), `desc`, `args` (defaults to the usage of `spec`), `args_fn` (live argument labels), `busy` (`run`, `reject`, `queue_request`, or `queue_command`; default `run`), `busy_fn` (synchronous argument-aware busy policy; nil uses `busy`, errors reject), `startup_ok` (default `false`), `hidden` (default `false`), and `override` (default `false`). Returns a `Reg` whose `:remove()` unregisters the command.",
            &["name", "handler", "opts"],
            move |lua,
                  (name, handler, opts): (
                String,
                LuaCallback<Context, ()>,
                Option<LuaCmdRegisterOpts>,
            )|
                  -> LuaResult<LuaReg> {
                let opts = opts.unwrap_or_default();
                let spec = opts
                    .spec
                    .map(|spec| super::cli::command_spec(spec, name.clone(), "cmd.register"))
                    .transpose()?;
                let args = match &spec {
                    Some(spec) if opts.args.is_empty() => spec.usage(),
                    _ => opts.args,
                };
                let busy = CommandBusyBehavior::parse(opts.busy.as_deref().unwrap_or("run"))
                    .map_err(LuaError::RuntimeError)?;
                let handle = LuaHandle::from_func(lua, handler.into_inner())?;
                let token = s
                    .register_command(
                        name.clone(),
                        RegisteredCommand {
                            handle,
                            token: 0,
                            description: opts.desc,
                            complete: opts.complete.map(|providers| completion_providers(lua, providers, spec.as_ref())).transpose()?,
                            args,
                            args_fn: opts.args_fn
                                .map(|callback| LuaHandle::from_func(lua, callback.into_inner()))
                                .transpose()?,
                            busy,
                            busy_fn: opts.busy_fn
                                .map(|callback| LuaHandle::from_func(lua, callback.into_inner()))
                                .transpose()?,
                            headless: opts.headless.unwrap_or(false),
                            control: opts.control.unwrap_or(false),
                            startup_ok: opts.startup_ok.unwrap_or(false),
                            hidden: opts.hidden.unwrap_or(false),
                            spec,
                        },
                        opts.override_existing,
                    )
                    .map_err(LuaError::RuntimeError)?;
                let s_for_reg = s.clone();
                Ok(LuaReg::new(move || {
                    s_for_reg.unregister_command_token(&name, token)
                }))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.private_fn(
            "__operand",
            &["name", "text"],
            move |lua, (name, text): (String, String)| {
                let commands = crate::lua::shared::lock(&s.commands);
                let Some((spec, handle)) = commands
                    .get(&name)
                    .and_then(|cmd| cmd.spec.as_ref().zip(cmd.complete.as_ref()))
                else {
                    return Ok(None);
                };
                let Some(operand) = spec.completion(&text) else {
                    return Ok(None);
                };
                let providers: mlua::Table = lua.registry_value(&handle.key)?;
                let provider: LuaValue = if operand.rest {
                    providers.raw_get("rest")?
                } else {
                    providers.raw_get(operand.args.len() + 1)?
                };
                if provider.is_nil() {
                    return Ok(None);
                }
                let row = lua.create_table()?;
                row.set("provider", provider)?;
                row.set("start", operand.start)?;
                row.set("query", operand.query)?;
                row.set("args", operand.args)?;
                row.set("raw", spec.raw)?;
                Ok(Some(row))
            },
        )?;
    }
    {
        let s = shared.clone();
        m.fn_(
            "list",
            "List registered commands by name. Each row has `{ name, desc, args, spec, args_fn, busy, busy_fn, headless, control, startup_ok, hidden }`. `spec` describes declared arguments and flags without flag defaults, or is nil. Listing never calls the callbacks.",
            &[],
            move |lua, ()| -> LuaResult<mlua::Table> {
                struct Row {
                    name: String,
                    desc: Option<String>,
                    args: Vec<String>,
                    spec: Option<crate::lua::CommandSpec>,
                    args_fn: Option<mlua::Function>,
                    busy: &'static str,
                    busy_fn: Option<mlua::Function>,
                    headless: bool,
                    control: bool,
                    startup_ok: bool,
                    hidden: bool,
                }
                let rows: Vec<Row> = s
                    .commands
                    .lock()
                    .map(|m| -> LuaResult<Vec<Row>> {
                        let mut rows = m
                            .iter()
                            .map(|(name, cmd)| -> LuaResult<Row> {
                                Ok(Row {
                                    name: name.clone(),
                                    desc: cmd.description.clone(),
                                    args: cmd.args.clone(),
                                    spec: cmd.spec.clone(),
                                    args_fn: cmd.args_fn.as_ref()
                                        .map(|handle| lua.registry_value(&handle.key))
                                        .transpose()?,
                                    busy: cmd.busy.as_str(),
                                    busy_fn: cmd.busy_fn.as_ref()
                                        .map(|handle| lua.registry_value(&handle.key))
                                        .transpose()?,
                                    headless: cmd.headless,
                                    control: cmd.control,
                                    startup_ok: cmd.startup_ok,
                                    hidden: cmd.hidden,
                                })
                            })
                            .collect::<LuaResult<Vec<_>>>()?;
                        rows.sort_by(|a, b| a.name.cmp(&b.name));
                        Ok(rows)
                    })
                    .unwrap_or_else(|_| Ok(Vec::new()))?;
                let table = lua.create_table()?;
                for (i, cmd) in rows.into_iter().enumerate() {
                    let row = lua.create_table()?;
                    row.set("name", cmd.name)?;
                    row.set("desc", cmd.desc)?;
                    row.set("args", cmd.args)?;
                    if let Some(spec) = cmd.spec {
                        row.set("spec", crate::lua::value::from_json(lua, &spec.discovery())?)?;
                    }
                    row.set("args_fn", cmd.args_fn)?;
                    row.set("busy", cmd.busy)?;
                    row.set("busy_fn", cmd.busy_fn)?;
                    row.set("headless", cmd.headless)?;
                    row.set("control", cmd.control)?;
                    row.set("startup_ok", cmd.startup_ok)?;
                    row.set("hidden", cmd.hidden)?;
                    table.set(i + 1, row)?;
                }
                Ok(table)
            },
        )?;
    }
    Ok(())
}
