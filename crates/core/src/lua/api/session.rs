//! `smelt.session` - the running session, the same under every frontend:
//! its id, live status, model-visible messages and context checkpoints.
//! Frontends with saved-session management add the rest.

use crate::host::{try_with_session, with_session, ContextWork};
use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;
use std::sync::Arc;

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
        "Install a model-context checkpoint without deleting transcript history. Takes `{ kind?, summary, first_live_message_index, tokens_before?, guard? }`; future model requests use the summary plus the original model-visible suffix starting at the 1-based `first_live_message_index`. When `guard` from `smelt.guard` is provided, the checkpoint is installed only while the guard is alive; otherwise it returns `nil`. Returns `true` when a checkpoint was installed, or `nil` when the boundary would be a no-op. Use `smelt.session.model_messages()` to read the model-visible messages after checkpointing.",
        &["spec"],
        |_, spec: mlua::Table| -> LuaResult<Option<bool>> {
            let Some(spec) = crate::lua::checkpoint::CheckpointSpec::parse(&spec)? else {
                return Ok(None);
            };
            let installed = with_session(|session| {
                session.install_checkpoint(
                    spec.kind,
                    spec.summary,
                    spec.first_live_message_index,
                    spec.tokens_before,
                )
            })?;
            Ok(installed.then_some(true))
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
