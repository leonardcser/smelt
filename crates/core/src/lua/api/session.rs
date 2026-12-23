//! `smelt.session` - the running session, the same under every frontend:
//! its id, live status, model-visible messages and context checkpoints.
//! Frontends with saved-session management add the rest.

use crate::host::{try_with_session, with_session, ContextWork};
use crate::lua::doc::Tier;
use crate::lua::index::LuaIndex;
use crate::lua::lua_type::LuaType;
use crate::lua::module::LuaMod;
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::sync::Arc;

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

/// Lua handle of [`ContextWork`]. Collecting it ends the work.
struct ContextWorkHandle(Box<dyn ContextWork>);

impl mlua::UserData for ContextWorkHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |_, this, ()| Ok(this.0.remove()));
        methods.add_method("alive", |_, this, ()| Ok(this.0.alive()));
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

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "session",
        "The running session: id, live status, model-visible messages and context checkpoints. Metadata, turns, rewind and saved-session management are UiHost-only.",
        Tier::Host,
    )?;
    m.fn_(
        "id",
        "Stable session id used by canonical storage and provider cache routing.",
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
    let question = Arc::clone(shared);
    m.private_live_only_fn("__ask", &["text"], move |_, text: String| {
        let id = question.next_external_id();
        let sink = question.resume_sink();
        with_session(|session| {
            session.ask_private(
                text,
                Box::new(move |answer| {
                    sink.resolve_json(
                        id,
                        match answer {
                            Ok(text) => serde_json::json!({"value": text}),
                            Err(err) => serde_json::json!({"err": err}),
                        },
                    );
                }),
            )
        })?;
        Ok(id)
    })?;
    let submission = Arc::clone(shared);
    m.private_live_only_fn(
        "__submit",
        &["text"],
        move |_, text: String| -> LuaResult<u64> {
            if crate::lua::current_tool_invocation().is_some() {
                return Err(LuaError::runtime("tools cannot submit user turns"));
            }
            let (reply, receipt) = crate::host::TurnReply::channel();
            let id = submission.next_external_id();
            let sink = submission.resume_sink();
            if let Err(err) = with_session(|session| session.submit(text, reply))? {
                sink.resolve_json(id, serde_json::json!({"err": err}));
                return Ok(id);
            }
            sink.spawn_resolve(id, async move {
                match receipt.wait().await {
                    Ok(answer) => serde_json::json!({"value": answer}),
                    Err(err) => {
                        serde_json::json!({"err": err.to_string(), "details": err.details()})
                    }
                }
            });
            Ok(id)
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
            with_session(|session| {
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
            let messages = try_with_session(|session| session.model_messages())
                .transpose()
                .map_err(mlua::Error::runtime)?
                .unwrap_or_default();
            mlua::Table::from_lua(crate::lua::serde_to_lua_preserving_nulls(lua, &messages)?, lua)
        },
    )?;
    m.private_fn("_turn_epoch", &[], |_, ()| -> LuaResult<String> {
        Ok(try_with_session(|session| session.turn_epoch()).unwrap_or_default())
    })?;
    m.private_fn(
        "_context_recalculation",
        &["label"],
        |lua, label: String| -> LuaResult<mlua::Value> {
            let work = with_session(|session| session.begin_context_recalculation(label))?;
            lua.create_userdata(ContextWorkHandle(work))
                .map(mlua::Value::UserData)
        },
    )?;
    m.private_live_only_fn(
        "_set_compaction_preview",
        &["summary"],
        |_, summary: Option<String>| -> LuaResult<()> {
            try_with_session(|session| session.set_compaction_preview(summary));
            Ok(())
        },
    )?;
    Ok(())
}
