//! `smelt.session` - the running session, the same under every frontend:
//! its id, metadata, live status, events for the model and context
//! checkpoints. `smelt.sessions` reaches it as it reaches any other session.

use super::delivery::DeliverSpec;
use crate::busy::BusyToken;
use crate::host::{try_with_session, with_running_session, with_session};
use crate::lua::doc::Tier;
use crate::lua::index::LuaIndex;
use crate::lua::lua_type::LuaType;
use crate::lua::module::LuaMod;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;

/// Summary and boundary of `smelt.session.checkpoint`.
#[derive(LuaOpts)]
#[lua(name = "smelt.session.CheckpointSpec")]
struct CheckpointSpec {
    /// Text that replaces the messages before the boundary.
    summary: String,
    /// 1-based index of the first model-visible message kept word for word.
    first_live_message_index: LuaIndex,
    /// What made the checkpoint. Defaults to `compaction`.
    kind: Option<String>,
    /// Context tokens in use before the checkpoint.
    tokens_before: Option<u32>,
    /// Install the checkpoint only while this guard is alive.
    guard: Option<LuaGuard>,
}

/// A `smelt.guard` handle.
struct LuaGuard(mlua::Table);

impl LuaType for LuaGuard {
    fn lua_type() -> String {
        "smelt.Guard".into()
    }
}

impl FromLua for LuaGuard {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        mlua::Table::from_lua(value, lua).map(Self)
    }
}

/// A recalculation of the context under way. Collecting it ends the work.
struct ContextWork(BusyToken);

impl Drop for ContextWork {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl mlua::UserData for ContextWork {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |_, this, ()| Ok(this.0.release()));
        methods.add_method("alive", |_, this, ()| Ok(this.0.is_active()));
    }
}

fn status_table(lua: &Lua, status: crate::host::SessionStatus) -> LuaResult<mlua::Table> {
    let out = lua.create_table()?;
    let active = status.active_model.as_ref();
    out.set("model", active.map(|model| model.key.as_str()))?;
    out.set(
        "resolved",
        active.and_then(|model| model.catalog.resolved.as_deref()),
    )?;
    out.set("provider", active.map(|model| model.provider_type.as_str()))?;
    out.set("api_base", active.map(|model| model.api_base.as_str()))?;
    out.set("cost", status.cost)?;

    let marker = |pending: bool| if pending { "*" } else { "" };
    let mode = lua.create_table()?;
    mode.set("name", status.mode)?;
    mode.set("pending", status.mode_pending)?;
    mode.set("marker", marker(status.mode_pending))?;
    out.set("mode", mode)?;

    let reasoning = lua.create_table()?;
    reasoning.set("effort", status.reasoning)?;
    reasoning.set("pending", status.reasoning_pending)?;
    reasoning.set("marker", marker(status.reasoning_pending))?;
    out.set("reasoning", reasoning)?;

    let context = lua.create_table()?;
    if status.context_recalculating {
        context.set("state", "recalculating")?;
        context.set("previous_tokens", status.context_tokens)?;
    } else {
        context.set("state", "ready")?;
        context.set("tokens", status.context_tokens)?;
    }
    context.set("window", status.context_window)?;
    context.set("stale", status.context_stale)?;
    context.set("marker", if status.context_stale { "?" } else { "" })?;
    out.set("context", context)?;
    Ok(out)
}

fn usage_to_lua(lua: &Lua, usage: &protocol::TokenUsage) -> LuaResult<mlua::Table> {
    let t = lua.create_table()?;
    let input = u64::from(usage.prompt_tokens.unwrap_or(0));
    let output = u64::from(usage.completion_tokens.unwrap_or(0));
    let cache_read = u64::from(usage.cache_read_tokens.unwrap_or(0));
    let cache_write = u64::from(usage.cache_write_tokens.unwrap_or(0));
    let reasoning = u64::from(usage.reasoning_tokens.unwrap_or(0));
    let cached_input = cache_read + cache_write;
    let input_total = input + cached_input;
    let standard_total = input + output;
    t.set("input", input)?;
    t.set("output", output)?;
    t.set("cache_read", cache_read)?;
    t.set("cache_write", cache_write)?;
    t.set("cached_input", cached_input)?;
    t.set("input_total", input_total)?;
    t.set("reasoning", reasoning)?;
    t.set("standard_total", standard_total)?;
    // The denominator is input + cache_read: input is the count of tokens the
    // provider had to read fresh, cache_read is the count served from cache.
    // Together they cover the prefix this turn consumed.
    let denom = input + cache_read;
    if denom > 0 {
        t.set("cache_hit_ratio", cache_read as f64 / denom as f64)?;
    }
    Ok(t)
}

fn info_table(lua: &Lua, info: crate::host::SessionInfo) -> LuaResult<mlua::Table> {
    let out = lua.create_table()?;
    out.set("id", info.id)?;
    out.set("artifact_dir", info.artifact_dir.display().to_string())?;
    out.set("ephemeral", info.ephemeral)?;
    out.set("title", info.title)?;
    out.set("slug", info.slug)?;
    out.set("first_user_message", info.first_user_message.as_deref())?;
    out.set("parent_id", info.parent_id)?;
    out.set("created_at_ms", info.created_at_ms)?;
    out.set("updated_at_ms", info.updated_at_ms)?;
    out.set("session_cwd", info.cwd)?;
    out.set("history_count", info.history_count)?;
    out.set("message_count", info.message_count)?;
    out.set("message_count_approximate", info.message_count_approximate)?;
    out.set("turn_count", info.turn_count)?;
    out.set("compaction_count", info.compaction_count)?;
    out.set("tokens", usage_to_lua(lua, &info.usage)?)?;

    let worktree = lua.create_table()?;
    worktree.set("managed", info.worktree.managed)?;
    worktree.set("project", info.worktree.project)?;
    worktree.set("branch", info.worktree.branch)?;
    worktree.set("name", info.worktree.name)?;
    worktree.set("path", info.worktree.path)?;
    out.set("worktree", worktree)?;
    Ok(out)
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "session",
        "What only the running session can do: its id, metadata, live status, events for the model and context checkpoints. Submit to it and read it through `smelt.sessions.current()`.",
        Tier::Host,
    )?;
    m.fn_(
        "id",
        "Stable session id used by canonical storage and provider cache routing. Empty until the session opens, so also while the config loads. Read it in a task, tool or event handler.",
        &[],
        |_, ()| Ok(try_with_session(|session| session.session_id()).unwrap_or_default()),
    )?;
    m.fn_(
        "status",
        "Return compact live status for prompt/status bars: `{ model, resolved?, provider, api_base, mode = { name, pending, marker }, reasoning = { effort, pending, marker }, context = { state, tokens?, previous_tokens?, window, stale, marker }, cost }`. `resolved` names the model an alias currently runs. Context state is `ready` or `recalculating`. `context.tokens` is the latest provider-reported active-context count while `ready`, and `nil` before the first usage report. While recalculating, `tokens` is `nil` and `previous_tokens` keeps the last reading for display. Markers are `*` for pending config and `?` for stale readings.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            match try_with_session(|session| session.status()) {
                Some(status) => status_table(lua, status),
                None => lua.create_table(),
            }
        },
    )?;
    m.live_only_fn(
        "deliver",
        "Queue an event for the next model request, starting a turn if idle. Only the transcript shows the output of `process_ended`. Returns true, or `(nil, err)`.",
        &["spec"],
        |_, spec: DeliverSpec| -> LuaResult<(Option<bool>, Option<String>)> {
            let note = spec.into_note()?;
            Ok(match with_running_session(|session| session.deliver(note))? {
                Ok(()) => (Some(true), None),
                Err(error) => (None, Some(error)),
            })
        },
    )?;
    m.declaration_fn(
        "info",
        "Return current session metadata as `{ id, title?, slug?, first_user_message?, parent_id?, created_at_ms, updated_at_ms, session_cwd?, artifact_dir, ephemeral, history_count, message_count, message_count_approximate, turn_count, compaction_count, tokens, worktree }`. `artifact_dir` is the absolute directory for artifacts the session owns, such as plans: `artifacts/<id>/` under the state directory, or a temporary directory removed at exit for an ephemeral session. `worktree` is `{ managed, project, branch, name, path }`. Live model, context and cost readings are in `status()`. The table is empty while no session runs, such as while the config loads.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            match try_with_session(|session| session.info()).flatten() {
                Some(info) => info_table(lua, info),
                None => lua.create_table(),
            }
        },
    )?;
    m.live_only_fn(
        "checkpoint",
        "Install a model-context checkpoint without deleting transcript history. Future model requests use the summary plus the model-visible messages from the boundary on. Returns whether it was installed: false when the boundary changes nothing or `guard` is dead. Use `smelt.session.model_messages()` to read the model-visible messages after checkpointing.",
        &["spec"],
        |_, spec: CheckpointSpec| -> LuaResult<bool> {
            if let Some(LuaGuard(guard)) = spec.guard {
                if !guard.call_method::<bool>("alive", ())? {
                    return Ok(false);
                }
            }
            with_running_session(|session| {
                session.install_checkpoint(
                    spec.kind.unwrap_or_else(|| "compaction".into()),
                    spec.summary,
                    spec.first_live_message_index.0,
                    spec.tokens_before,
                )
            })
        },
    )?;
    m.fn_(
        "model_messages",
        "Return the model-visible message list for the next request as full `protocol::Message` rows, preserving multipart content, provider reasoning blocks, and tool metadata. If the session has a context checkpoint, this is the checkpoint summary plus retained live tail; otherwise it is the persisted transcript. Read-only.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let messages = with_running_session(|session| session.model_messages())?
                .map_err(mlua::Error::runtime)?;
            mlua::Table::from_lua(crate::lua::serde_to_lua_preserving_nulls(lua, &messages)?, lua)
        },
    )?;
    m.declaration_fn(
        "resume_argv",
        "Return the command that reopens this session, such as `{ \"smelt\", \"--resume\", id }`, or `nil` while there is nothing to resume: the session is ephemeral or empty. Resuming restores the session's model, mode and reasoning effort. The program is `smelt` when that name on `PATH` runs this binary, else the binary's path. Quote it for a shell with `smelt.shell.join`.",
        &[],
        |_, ()| Ok(try_with_session(|session| session.resume_argv()).flatten()),
    )?;
    m.live_only_fn(
        "rewind_to",
        "Rewind the session to the user turn at `history_index`, as `rewind_points()` returns it, putting that turn's text back in the prompt. Stored targets prepare in the background and apply only if the session and draft remain unchanged.",
        &["history_index"],
        |_, history_index: LuaIndex| with_session(|session| session.rewind_to(history_index.0)),
    )?;
    m.private_fn("_turn_epoch", &[], |_, ()| -> LuaResult<String> {
        Ok(try_with_session(|session| session.turn_epoch()).unwrap_or_default())
    })?;
    m.private_fn(
        "_context_recalculation",
        &["label"],
        |lua, label: String| -> LuaResult<mlua::Value> {
            let work = with_running_session(|session| session.begin_context_recalculation(label))?;
            lua.create_userdata(ContextWork(work))
                .map(mlua::Value::UserData)
        },
    )?;
    m.private_live_only_fn(
        "_set_compaction_preview",
        &["summary"],
        |_, summary: Option<String>| -> LuaResult<()> {
            with_running_session(|session| session.set_compaction_preview(summary))
        },
    )?;
    Ok(())
}
