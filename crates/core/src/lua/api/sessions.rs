//! `smelt.sessions`: every session by its ID, whether this process runs it,
//! another one does, or it is only saved.
use crate::host::{try_with_core, try_with_session, with_core, with_session, PendingReply};
use crate::lua::event_stream::EventStream;
use crate::lua::index::LuaIndex;
use crate::lua::{doc::Tier, module::LuaMod, value, LuaJson, LuaShared};
use mlua::prelude::*;
use serde_json::json;
use smelt_control::wire::{Operation, Reply};
use smelt_control::{public_status::PublicStatus, Client, Event};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::{CancellationToken, DropGuard};

fn is_current(id: &str) -> bool {
    try_with_session(|session| session.session_id() == id).unwrap_or(false)
}

/// Another session, as this one reaches it.
fn client(id: &str) -> LuaResult<Client> {
    let storage = with_core(|core| core.sessions.clone())?;
    let client = crate::sessions::client(id, &storage);
    Ok(match try_with_session(|session| session.session_id()) {
        Some(from) => client.from_session(from),
        None => client,
    })
}

/// A tool runs inside a turn, which can neither start nor await another one of
/// its own session.
fn needs_idle_session(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Send { .. }
            | Operation::Steer { .. }
            | Operation::Run { .. }
            | Operation::Wait { .. }
    )
}

fn answer(reply: Reply) -> impl FnOnce(&Lua) -> LuaResult<LuaValue> {
    let answer = match reply {
        Ok(value) => json!({ "value": value }),
        Err(error) => json!({ "err": error.to_string(), "details": error.details() }),
    };
    move |lua| value::from_json(lua, &answer)
}

fn call(
    lua: &Lua,
    shared: &LuaShared,
    (id, method, params): (String, String, LuaTable),
) -> LuaResult<u64> {
    let operation = Operation::parse(&method, value::table_to_json(lua, &params)?)
        .ok_or_else(|| LuaError::runtime(format!("unknown session method '{method}'")))?
        .map_err(LuaError::runtime)?;
    let reply = if is_current(&id) {
        if crate::lua::current_tool_invocation().is_some() && needs_idle_session(&operation) {
            return Err(LuaError::runtime("tools cannot submit user turns"));
        }
        with_session(|session| session.call(operation))?
    } else {
        let client = client(&id)?;
        PendingReply::waiting(async move { client.call(operation).await })
    };
    let (task, sink) = (shared.next_external_id(), shared.resume_sink());
    match reply {
        PendingReply::Ready(reply) => sink.resolve_with(task, answer(reply)),
        PendingReply::Waiting(reply) => {
            let cancel = crate::lua::current_task_cancel().unwrap_or_default();
            sink.spawn_with(task, async move {
                answer(tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err("cancelled".into()),
                    reply = reply => reply,
                })
            });
        }
    }
    Ok(task)
}

/// Lua's end of a session's events. Collecting it ends the subscription.
struct Events {
    stream: EventStream<serde_json::Value>,
    _subscription: DropGuard,
}

impl LuaUserData for Events {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("arm", |_, this, task: u64| {
            this.stream.arm(task);
            Ok(())
        });
        methods.add_method("close", |_, this, ()| {
            this.stream.close();
            Ok(())
        });
    }
}

/// How many events wait for a slow handler before the session reports a gap.
const PENDING_EVENTS: usize = 256;

fn events(shared: &LuaShared, id: &str) -> LuaResult<Events> {
    let stream = EventStream::new(shared.resume_sink());
    let subscription = CancellationToken::new();
    let own = is_current(id)
        .then(|| with_session(|session| session.observe()))
        .transpose()?;
    let client = client(id)?;
    let (output, ended) = (stream.clone(), subscription.clone());
    tokio::spawn(ended.run_until_cancelled_owned(async move {
        let push = |event: Event| output.push_bounded(json!(event), PENDING_EVENTS);
        let result = match own {
            Some(mut events) => {
                while let Some(event) = events.next().await {
                    push(event).await;
                }
                Ok(())
            }
            None => match client.events().await {
                Ok(mut events) => loop {
                    match events.next().await {
                        Ok(Some(event)) => push(event.event).await,
                        Ok(None) => break Ok(()),
                        Err(error) => break Err(error),
                    }
                },
                Err(error) => Err(error.to_string()),
            },
        };
        let closed = json!({ "event": "closed", "error": result.err() });
        output.push_bounded(closed, PENDING_EVENTS).await;
        output.end();
    }));
    Ok(Events {
        stream,
        _subscription: subscription.drop_guard(),
    })
}

fn live_row(status: PublicStatus, places: &mut smelt_worktree::Placer) -> serde_json::Value {
    let report = status.report;
    let (_, same_project) = places.lookup(Path::new(&report.workspace.cwd));
    json!({
        "id": report.session.id,
        "title": report.session.title,
        "cwd": report.workspace.cwd,
        "branch": report.workspace.branch,
        "state": report.state,
        "control": report.control.is_some(),
        "started_by": report.session.started_by,
        "created_at_ms": report.session.created_at_ms,
        "since_ms": status.state_since_ms,
        "same_project": same_project,
    })
}

/// A saved session as `smelt.sessions.list` returns it.
#[derive(serde::Serialize)]
struct SessionEntry {
    id: String,
    title: Option<String>,
    slug: Option<String>,
    subtitle: Option<String>,
    mode: Option<String>,
    cwd: Option<String>,
    project: Option<ProjectEntry>,
    worktree: Option<String>,
    /// The directory, or the worktree, the session ran in is gone.
    gone: bool,
    parent_id: Option<String>,
    started_by: Option<String>,
    updated_at_ms: u64,
    created_at_ms: u64,
    size_bytes: Option<u64>,
}

/// The project a listed session ran in.
#[derive(Clone, serde::Serialize)]
struct ProjectEntry {
    name: String,
    root: String,
    /// Whether it is the project of the current working directory.
    current: bool,
}

impl SessionEntry {
    fn new(meta: smelt_session::SessionListMeta, places: &mut smelt_worktree::Placer) -> Self {
        let place = meta.cwd.as_deref().map(|cwd| places.lookup(cwd.as_ref()));
        let project = place.map(|(place, current)| ProjectEntry {
            name: place.project_name.clone(),
            root: place.project.display().to_string(),
            current,
        });
        Self {
            id: meta.id,
            title: meta.title,
            slug: meta.slug,
            subtitle: meta.first_user_message.as_deref().map(str::to_owned),
            mode: meta.mode,
            cwd: meta.cwd,
            project,
            worktree: place.and_then(|(place, _)| place.worktree.clone()),
            gone: place.is_some_and(|(place, _)| !place.exists),
            parent_id: meta.parent_id,
            started_by: meta.started_by,
            updated_at_ms: meta.updated_at_ms,
            created_at_ms: meta.created_at_ms,
            size_bytes: meta.text_bytes,
        }
    }
}

/// The current directory and the configured worktree root.
fn placement(shared: &LuaShared) -> (PathBuf, Option<PathBuf>) {
    let root = try_with_core(|core| PathBuf::from(&core.config.settings.worktree_root));
    (shared.evaluation_cwd(), root)
}

pub(super) fn register(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "sessions",
        "Every session by its ID, whether it is this one, runs elsewhere on this machine or is only saved. Start sessions, submit work, read results, list and search. The terminal UI adds loading, previews and deletion.",
        Tier::Host,
    )?;
    let calls = Arc::clone(shared);
    m.private_live_only_fn("__call", &["id", "method", "params"], move |lua, args| {
        call(lua, &calls, args)
    })?;
    let observed = Arc::clone(shared);
    m.private_live_only_fn(
        "__events",
        &["id"],
        move |lua, id: String| -> LuaResult<LuaValue> {
            let events = events(&observed, &id)?;
            lua.create_userdata(events).map(LuaValue::UserData)
        },
    )?;
    let started = Arc::clone(shared);
    m.private_live_only_fn("__start", &["opts"], move |lua, options| {
        super::start::start(lua, &started, options)
    })?;
    let live = Arc::clone(shared);
    m.private_live_only_fn("__live", &[], move |_, ()| -> LuaResult<u64> {
        let (cwd, root) = placement(&live);
        Ok(live.start_blocking(move || {
            let mut places = smelt_worktree::Placer::new(&cwd, root.as_deref());
            let rows: Vec<_> = smelt_control::reachable()?
                .into_iter()
                .map(|status| live_row(status, &mut places))
                .collect();
            LuaJson::new(rows)
        }))
    })?;
    let list = Arc::clone(shared);
    m.private_live_only_fn(
        "__list",
        &["started_by"],
        move |_, starter: Option<String>| -> LuaResult<u64> {
            let storage = with_core(|core| core.sessions.clone())?;
            let current = try_with_session(|session| session.session_id());
            let (cwd, root) = placement(&list);
            Ok(list.start_blocking(move || {
                let sessions = storage
                    .list_all_sessions()
                    .map_err(|error| error.to_string())?;
                let mut places = smelt_worktree::Placer::new(&cwd, root.as_deref());
                let entries: Vec<SessionEntry> = sessions
                    .into_iter()
                    .filter(|meta| Some(&meta.id) != current.as_ref())
                    .filter(|meta| starter.is_none() || meta.started_by == starter)
                    .map(|meta| SessionEntry::new(meta, &mut places))
                    .collect();
                LuaJson::new(entries)
            }))
        },
    )?;
    let search = Arc::clone(shared);
    m.private_live_only_fn(
        "__search",
        &["query"],
        move |_, query: String| -> LuaResult<u64> {
            let storage = with_core(|core| core.sessions.clone())?;
            Ok(search.start_blocking(move || {
                let matches: Vec<_> = storage
                    .search_matches(&query)
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .map(|hit| {
                        json!({
                            "id": hit.id,
                            "history_index": LuaIndex(hit.history_idx as usize),
                            "user_match": hit.user_match,
                        })
                    })
                    .collect();
                LuaJson::new(matches)
            }))
        },
    )
}
