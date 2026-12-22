//! `smelt.cmd` - register/list slash commands. `run` is added by the TUI after host-API init.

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
    /// takes; its `name` is ignored, so one spec serves every alias. The handler then also gets the
    /// parsed `args`, `flags` and `rest`, and a parse error is shown instead of
    /// running it.
    pub spec: Option<super::cli::LuaCommandSpec>,
    /// Path completion by 1-based position, or `rest` after `--`. Each entry is
    /// `file`, `dir`, `path` (both), or a function `(query, limit, args)` returning
    /// `{ items, searching?, scanning? }`. Requires `spec`.
    pub complete: Option<mlua::Table>,
    /// Return live argument labels for this command's hint. Overrides `args`;
    /// errors or invalid results fall back to `args`.
    pub args_fn: Option<LuaCallback<(), Vec<String>>>,
    /// Busy behavior while an agent turn is running: `run` (default), `reject`, `queue_request`, or `queue_command`.
    pub busy: Option<String>,
    /// Synchronously choose busy behavior from the trailing command arguments.
    /// Returning nil uses `busy`; errors or invalid results reject the command.
    pub busy_fn: Option<LuaCallback<Option<String>, Option<String>>>,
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

/// What a slash command handler gets: the text after the command name,
/// then, with `opts.spec`, its parsed free arguments, flag values and
/// arguments after `--`.
struct CommandHandlerArgs;

impl crate::lua::lua_type::LuaTypeTuple for CommandHandlerArgs {
    const ARITY: usize = 4;
    fn lua_param_list(_: &[&'static str]) -> String {
        "text: string?, args: string[]?, flags: table<string, any>?, rest: string[]?".into()
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "cmd",
        "Register and list slash commands. `cmd.run` is injected by the TUI layer so it can access the live app state.",
        Tier::Host,
    )?;
    {
        let s = shared.clone();
        m.fn_(
            "register",
            "Register a slash command `name` whose `handler` is invoked when the user runs it, with the text after the name. With `opts.spec`, a `smelt.cli.CommandSpec`, the handler is called as `handler(text, args, flags, rest)` with the arguments parsed as `smelt <name>` parses them; a parse error is shown as `/name: error` instead. `opts` accepts `spec`, `complete` (path providers by argument position or `rest`), `desc`, `args` (defaults to the usage of `spec`), `args_fn` (live argument labels), `busy` (`run`, `reject`, `queue_request`, or `queue_command`; default `run`), `busy_fn` (synchronous argument-aware busy policy; nil uses `busy`, errors reject), `startup_ok` (default `false`), `hidden` (default `false`), and `override` (default `false`). Returns a `Reg` whose `:remove()` unregisters the command.",
            &["name", "handler", "opts"],
            move |lua,
                  (name, handler, opts): (
                String,
                LuaCallback<CommandHandlerArgs, ()>,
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
            "Return every registered slash command as a Lua array of `{ name, desc, args, args_fn, busy, busy_fn, startup_ok, hidden }` rows. Sorted by name. Argument and busy-policy callbacks are returned without being invoked.",
            &[],
            move |lua, ()| -> LuaResult<mlua::Table> {
                struct Row {
                    name: String,
                    desc: Option<String>,
                    args: Vec<String>,
                    args_fn: Option<mlua::Function>,
                    busy: &'static str,
                    busy_fn: Option<mlua::Function>,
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
                                    args_fn: cmd.args_fn.as_ref()
                                        .map(|handle| lua.registry_value(&handle.key))
                                        .transpose()?,
                                    busy: cmd.busy.as_str(),
                                    busy_fn: cmd.busy_fn.as_ref()
                                        .map(|handle| lua.registry_value(&handle.key))
                                        .transpose()?,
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
                for (
                    i,
                    Row {
                        name,
                        desc,
                        args,
                        args_fn,
                        busy,
                        busy_fn,
                        startup_ok,
                        hidden,
                    },
                ) in rows.into_iter().enumerate()
                {
                    let row = lua.create_table()?;
                    row.set("name", name)?;
                    if let Some(d) = desc {
                        row.set("desc", d)?;
                    }
                    row.set("args_fn", args_fn)?;
                    let args_tbl = lua.create_table()?;
                    for (j, a) in args.iter().enumerate() {
                        args_tbl.set(j + 1, a.as_str())?;
                    }
                    row.set("args", args_tbl)?;
                    row.set("busy", busy)?;
                    row.set("busy_fn", busy_fn)?;
                    row.set("startup_ok", startup_ok)?;
                    row.set("hidden", hidden)?;
                    table.set(i + 1, row)?;
                }
                Ok(table)
            },
        )?;
    }
    Ok(())
}
