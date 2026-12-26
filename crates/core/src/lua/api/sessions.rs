//! `smelt.sessions`: every session by its address, whether this process runs it,
//! another one does, on any machine, or it is only saved.
use crate::host::{
    try_with_core, try_with_session, try_with_session_elsewhere, with_core, with_part,
    with_running_session, with_session, PendingReply,
};
use crate::lua::event_stream::EventStream;
use crate::lua::index::LuaIndex;
use crate::lua::{doc::Tier, module::LuaMod, value, LuaJson, LuaShared};
use mlua::prelude::*;
use serde_json::json;
use smelt_control::public_status::{PublicState, PublicStatus};
use smelt_control::wire::{Operation, Reply};
use smelt_control::{Client, Event, Host, SavedProject, SavedSession, SessionError};
use smelt_session::SessionStorage;
use smelt_worktree::Placer;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::{CancellationToken, DropGuard};

fn is_current(id: &str) -> bool {
    try_with_session(|session| session.session_id() == id).unwrap_or(false)
}

/// Where addresses start: the machine of the session, or with `here` the one of
/// this process.
fn root(here: bool) -> LuaResult<Host> {
    let elsewhere = try_with_session_elsewhere(|session| session.host).flatten();
    match elsewhere.filter(|_| !here) {
        Some(host) => Ok(host),
        None => with_core(|core| core.host.clone()),
    }
}

/// Another session, as this one reaches it.
fn client(address: &str, here: bool) -> LuaResult<Client> {
    let client = root(here)?.session(address);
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
    (id, method, params, here): (String, String, LuaTable, Option<bool>),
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
        let client = client(&id, here.unwrap_or(false))?;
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

fn events(shared: &LuaShared, id: &str, here: bool) -> LuaResult<Events> {
    let stream = EventStream::new(shared.resume_sink());
    let subscription = CancellationToken::new();
    let own = is_current(id)
        .then(|| with_running_session(|session| session.observe()).ok())
        .flatten();
    let client = client(id, here)?;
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

/// A running session as `smelt.sessions.live` returns it.
#[derive(serde::Serialize)]
struct LiveEntry {
    id: String,
    host: Option<String>,
    title: Option<String>,
    cwd: String,
    project: String,
    branch: String,
    state: PublicState,
    control: bool,
    messages: bool,
    started_by: Option<String>,
    created_at_ms: u64,
    since_ms: u64,
    same_project: bool,
}

/// A saved session as `smelt.sessions.list` returns it.
#[derive(serde::Serialize)]
struct SavedEntry {
    #[serde(flatten)]
    session: SavedSession,
    host: Option<String>,
    project: Option<ProjectEntry>,
}

/// The project a listed session ran in.
#[derive(serde::Serialize)]
struct ProjectEntry {
    #[serde(flatten)]
    project: SavedProject,
    /// Whether it is the project of the current working directory.
    current: bool,
}

/// Tells which sessions work in the project of the current directory. On
/// another machine that is the one of the same name.
struct Places {
    cwd: PathBuf,
    places: Placer,
}

impl Places {
    fn new(cwd: PathBuf, worktree_root: Option<PathBuf>) -> Self {
        let places = Placer::new(&cwd, worktree_root.as_deref());
        Self { cwd, places }
    }

    fn has(&mut self, name: &str) -> bool {
        self.places.lookup(&self.cwd).0.project_name == name
    }

    fn live(&mut self, status: PublicStatus, host: &Host) -> LiveEntry {
        let report = status.report;
        let same_project = match host.is_here() {
            true => self.places.lookup(Path::new(&report.workspace.cwd)).1,
            false => self.has(&report.workspace.project),
        };
        LiveEntry {
            id: host.address(&report.session.id),
            host: host.name(),
            title: report.session.title,
            cwd: report.workspace.cwd,
            project: report.workspace.project,
            branch: report.workspace.branch,
            state: report.state,
            control: report.control.is_some(),
            messages: report.messages,
            started_by: report.session.started_by,
            created_at_ms: report.session.created_at_ms,
            since_ms: status.state_since_ms,
            same_project,
        }
    }
}

fn saved_entry(mut session: SavedSession, current: bool, host: &Host) -> SavedEntry {
    session.id = host.address(&session.id);
    session.parent_id = session.parent_id.map(|id| host.address(&id));
    SavedEntry {
        project: (session.project.take()).map(|project| ProjectEntry { project, current }),
        session,
        host: host.name(),
    }
}

/// The current directory and the configured worktree root.
fn placement(shared: &LuaShared) -> (PathBuf, Option<PathBuf>) {
    let root = try_with_core(|core| PathBuf::from(&core.config.settings.worktree_root));
    (shared.evaluation_cwd(), root)
}

/// The machine that this one calls `name`, or this one.
fn machine(name: Option<String>) -> LuaResult<Host> {
    let here = with_core(|core| core.host.clone())?;
    Ok(name.map_or(here.clone(), |name| here.host(&name)))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SessionError> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| error.to_string().into())
}

async fn live(
    host: Host,
    cwd: PathBuf,
    worktree_root: Option<PathBuf>,
) -> Result<Vec<LiveEntry>, SessionError> {
    let running = host.list().await?.sessions;
    blocking(move || {
        let mut places = Places::new(cwd, worktree_root);
        let running = running.into_iter();
        running.map(|status| places.live(status, &host)).collect()
    })
    .await
}

async fn saved(
    host: Host,
    storage: SessionStorage,
    started_by: Option<String>,
    cwd: PathBuf,
    worktree_root: Option<PathBuf>,
) -> Result<Vec<SavedEntry>, SessionError> {
    if host.is_here() {
        return blocking(move || {
            let mut places = Placer::new(&cwd, worktree_root.as_deref());
            let saved = crate::sessions::list(&storage, started_by.as_deref(), &mut places)?;
            let entries = saved.into_iter();
            Ok(entries
                .map(|(session, current)| saved_entry(session, current, &host))
                .collect())
        })
        .await?;
    }
    let saved = host.saved(started_by.as_deref()).await?;
    blocking(move || {
        let mut places = Places::new(cwd, worktree_root);
        let entries = saved.into_iter().map(|session| {
            let project = session.project.as_ref();
            let current = project.is_some_and(|project| places.has(&project.name));
            saved_entry(session, current, &host)
        });
        entries.collect()
    })
    .await
}

pub(super) fn register(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "sessions",
        "Every session by its ID, whether it is this one, runs in another process or is only saved. `dev-vm/<id>` is one of another machine, by the name that `ssh` knows it by. Start sessions, submit work, read results, list and search.",
        Tier::Host,
    )?;
    m.live_only_fn(
        "load",
        "Show the saved or running session `id` in this UI, which starts it if it is not running. The one shown before ends once it has nothing left to do, unless it runs in the background. In a session, show `id` in the UIs of this one. Raises an error if there are none.",
        &["id"],
        |_, id: String| -> LuaResult<()> {
            with_part(|part| part.show_session(id))?.map_err(LuaError::RuntimeError)
        },
    )?;
    let calls = Arc::clone(shared);
    m.private_live_only_fn(
        "__call",
        &["id", "method", "params", "here"],
        move |lua, args| call(lua, &calls, args),
    )?;
    let observed = Arc::clone(shared);
    m.private_live_only_fn(
        "__events",
        &["id", "here"],
        move |lua, (id, here): (String, Option<bool>)| -> LuaResult<LuaValue> {
            let events = events(&observed, &id, here.unwrap_or(false))?;
            lua.create_userdata(events).map(LuaValue::UserData)
        },
    )?;
    let started = Arc::clone(shared);
    m.private_live_only_fn("__start", &["opts"], move |lua, options| {
        super::start::start(lua, &started, options)
    })?;
    let running = Arc::clone(shared);
    m.private_live_only_fn(
        "__live",
        &["host"],
        move |_, name: Option<String>| -> LuaResult<u64> {
            let (cwd, root) = placement(&running);
            let entries = live(machine(name)?, cwd, root);
            Ok(running.start_cancellable(async move {
                LuaJson::new(entries.await.map_err(|error| error.to_string())?)
            }))
        },
    )?;
    let list = Arc::clone(shared);
    m.private_live_only_fn(
        "__list",
        &["host", "started_by"],
        move |_, (name, starter): (Option<String>, Option<String>)| -> LuaResult<u64> {
            let storage = with_core(|core| core.sessions.clone())?;
            let current = try_with_session(|session| session.session_id());
            let (cwd, root) = placement(&list);
            let entries = saved(machine(name)?, storage, starter, cwd, root);
            Ok(list.start_cancellable(async move {
                let mut entries = entries.await.map_err(|error| error.to_string())?;
                entries.retain(|entry| Some(&entry.session.id) != current.as_ref());
                LuaJson::new(entries)
            }))
        },
    )?;
    let search = Arc::clone(shared);
    m.private_live_only_fn(
        "__search",
        &["query", "host"],
        move |_, (query, name): (String, Option<String>)| -> LuaResult<u64> {
            let host = machine(name)?;
            Ok(search.start_cancellable(async move {
                let found = host.search(&query).await.map_err(|e| e.to_string())?;
                let matches = found.into_iter().map(|hit| {
                    json!({
                        "id": host.address(&hit.session),
                        "history_index": LuaIndex(hit.history_index),
                        "user_match": hit.user_match,
                    })
                });
                LuaJson::new(matches.collect::<Vec<_>>())
            }))
        },
    )
}
