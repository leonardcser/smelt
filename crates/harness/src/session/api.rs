//! What Lua of the session can do beyond the API that every part of smelt has.
//! A UI registers it as well: there each function asks the session.

use super::custom_commands::CommandOverrides;
use super::lua::{try_with, with};
use super::rewind::{RewindPage, RewindPageRequest};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::{Home, Tier};
use smelt_core::lua::index::LuaIndex;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::{LuaJson, LuaShared};
use std::sync::Arc;

pub fn register(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    register_session(lua, smelt, shared)?;
    register_viewers(lua)?;
    register_commands(lua, smelt)?;
    register_model(lua, smelt)?;
    register_worktree(lua, smelt, shared)?;
    crate::releases::register(lua, smelt, shared)
}

static REWIND_PAGE_READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// A cancelled Lua task does not release capacity until its physical read exits.
async fn run_rewind_page_read(
    cancel: tokio_util::sync::CancellationToken,
    read: impl FnOnce(&tokio_util::sync::CancellationToken) -> Result<RewindPage, String>
        + Send
        + 'static,
) -> Result<RewindPage, String> {
    let permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("rewind page cancelled".into()),
        permit = REWIND_PAGE_READERS.acquire() => permit.map_err(|error| error.to_string())?,
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if cancel.is_cancelled() {
            return Err("rewind page cancelled".into());
        }
        read(&cancel)
    })
    .await
    .map_err(|error| format!("rewind page worker failed: {error}"))?
}

/// Options for `smelt.session.set_title`.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.session.SetTitleOpts")]
pub(crate) struct SetTitleOpts {
    /// Session slug. Defaults to one derived from the title.
    pub slug: Option<String>,
    /// History length the title belongs to, as `info().history_count`
    /// reported it. Defaults to the current length.
    pub history_count: Option<usize>,
}

/// Options of `smelt.session.fork_aside`.
#[derive(Default, LuaOpts)]
#[lua(name = "smelt.session.ForkAsideOpts")]
struct ForkAsideOpts {
    /// Messages that follow the copied conversation, in the shape `smelt.engine.ask` takes.
    messages: Option<mlua::Table>,
    /// Replaces the copied title.
    title: Option<String>,
}

struct RewindPageTask(Option<RewindPageRequest>);
impl mlua::UserData for RewindPageTask {}

fn register_session(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m =
        LuaMod::extend(lua, smelt.get("session")?, "smelt.session", Tier::Host).at(Home::Change);
    m.live_only_fn(
        "control",
        "Return whether local control is active. Pass a boolean to override the control setting until smelt exits, as with `/control on` or `/control off`.",
        &["enabled"],
        |_, enabled: Option<bool>| -> LuaResult<bool> {
            if enabled.is_some() { smelt_core::lua::require_local()?; }
            with(|app| app.session_control(enabled))
        },
    )?;
    m.live_only_fn(
        "accept_messages",
        "Accept messages that other agents send with the `message` of a `smelt.sessions` handle, even while local control is off. Lasts until this is called with `false` or smelt exits.",
        &["accept"],
        |_, accept: bool| -> LuaResult<()> {
            smelt_core::lua::require_local()?;
            with(|app| app.accept_messages(accept))
        },
    )?;
    m.live_only_fn(
        "set_title",
        "Set the session title, update the task label and save the session. Read the title and slug with `info()`. `opts.slug` defaults to one derived from the title. `opts.history_count` ties the title to that history length, the `info().history_count` read when the turn it names was submitted, so a rewind past it restores the earlier title.",
        &["title", "opts"],
        |_, (title, opts): (String, Option<SetTitleOpts>)| -> LuaResult<()> {
            let opts = opts.unwrap_or_default();
            with(|app| {
                let slug = opts
                    .slug
                    .unwrap_or_else(|| smelt_buffer::text::slugify(&title));
                app.set_session_title(title, slug, opts.history_count);
            })?;
            Ok(())
        },
    )?;
    m.live_only_fn(
        "context_note",
        "Set or clear a named hidden model-visible context note. `context_note(name, text)` creates or replaces that note for future turns; `context_note(name, nil)` clears it. Named notes do not replace each other, so plugins can maintain independent steering state.",
        &["name", "text"],
        |_, (name, text): (String, Option<String>)| -> LuaResult<()> {
            let name = smelt_buffer::text::trim_whitespace(&name).to_owned();
            if name.is_empty() {
                return Err(LuaError::RuntimeError(
                    "smelt.session.context_note: name must be non-empty".into(),
                ));
            }
            with(|app| app.set_context_note(name, text))
        },
    )?;
    let archive_sink = shared.resume_sink();
    m.private_live_only_fn(
        "__start_archive",
        &["task_id", "goal"],
        move |_, (task_id, goal): (u64, String)| -> LuaResult<()> {
            let resolve = session_saved(archive_sink.clone(), task_id);
            let started = with(|app| app.archive_history(goal, resolve.clone()))?;
            if let Err(error) = started {
                resolve(Err(error));
            }
            Ok(())
        },
    )?;
    m.live_only_fn(
        "switch_cwd",
        "Request a coherent project-context transition. Relative paths resolve from the current cwd, and a leading `~` resolves from the runtime home. Lua project config, process and engine cwd, session metadata, prompt inputs, permissions, and watcher roots commit together. The transition is pending when this returns. Sequential model tool callbacks commit at tool completion before their result is released; concurrent model tool callbacks are rejected, and other callers commit when the event loop reaches an idle safe point. Returns `{ cwd }`, the resolved target, or `nil, err` when the path is not a usable directory.",
        &["path"],
        |lua, path: String| -> LuaResult<(Option<mlua::Table>, Option<String>)> {
            smelt_core::lua::require_local()?;
            let path = std::path::PathBuf::from(smelt_buffer::text::trim_whitespace(&path));
            match with(|app| app.change_cwd(path))? {
                Ok(cwd) => {
                    let out = lua.create_table()?;
                    out.set("cwd", cwd)?;
                    Ok((Some(out), None))
                }
                Err(err) => Ok((None, Some(err))),
            }
        },
    )?;
    m.at(Home::Session).live_only_fn(
        "context_breakdown",
        "Measure the next-turn prompt inputs without making a model request. Returns ordered `sections` (`kind`, `name`, `bytes`), `tools` (`name`, `bytes`), `system_bytes`, `tool_bytes` (JSON array), `history_bytes` (model-visible message JSON), `message_count`, and `native`. Section kinds are `system`, `skills`, `instructions`, `plugins`, or `mcp`. Includes active Lua and MCP tools filtered for the current mode. Byte counts are not provider token counts; use approximately one token per four bytes. Native backends own additional hidden context not measured here. Explicitly materializes model-visible history, so call on demand rather than in render loops.",
        &[],
        |lua, ()| -> LuaResult<mlua::Value> {
            let breakdown = with(|app| app.context_breakdown())?
                .map_err(mlua::Error::runtime)?;
            smelt_core::lua::serde_to_lua(lua, &breakdown)
        },
    )?;
    m.private_live_only_fn(
        "__prepare_rewind_points",
        &["before"],
        |lua, before: Option<LuaIndex>| -> LuaResult<mlua::Value> {
            let before = before.map(|index| index.0);
            let request = with(|app| app.rewind_page_request(before))?;
            if request.needs_storage() {
                Ok(mlua::Value::UserData(
                    lua.create_userdata(RewindPageTask(Some(request)))?,
                ))
            } else {
                let page = request.read().map_err(mlua::Error::RuntimeError)?;
                smelt_core::lua::serde_to_lua(lua, &page.to_json())
            }
        },
    )?;
    let turns = Arc::clone(shared);
    m.private_live_only_fn(
        "__rewind_points",
        &["request"],
        move |_, request: mlua::Value| -> LuaResult<u64> {
            let request = request
                .as_userdata()
                .ok_or_else(|| mlua::Error::RuntimeError("expected rewind page request".into()))?
                .borrow_mut::<RewindPageTask>()?
                .0
                .take()
                .ok_or_else(|| {
                    mlua::Error::RuntimeError("rewind page request already started".into())
                })?;
            let cancel = smelt_core::lua::current_task_cancel().ok_or_else(|| {
                mlua::Error::RuntimeError("rewind page requires a Lua task".into())
            })?;
            Ok(turns.start(async move {
                let page = run_rewind_page_read(cancel, move |cancel| {
                    request.read_cancellable(&|| cancel.is_cancelled())
                })
                .await?;
                LuaJson::new(page.to_json())
            }))
        },
    )?;
    let messages = Arc::clone(shared);
    m.private_live_only_fn(
        "__message_image",
        &["history_index", "index"],
        move |_, (message, index): (LuaIndex, LuaIndex)| -> LuaResult<u64> {
            let read = with(|app| {
                let history = app.conversation.document().history();
                history.range_read(message.0..message.0.saturating_add(1))
            })?;
            Ok(messages.start_blocking(move || {
                let items = read.read()?;
                let Some(protocol::HistoryItem::User { content, .. }) = items.first() else {
                    return Err("no user message there".to_owned());
                };
                let image = content.images().nth(index.0);
                let (_, data_url) = image.ok_or("the message has no such image")?;
                Ok(data_url.to_owned())
            }))
        },
    )?;
    m.live_only_fn(
        "retry_persistence",
        "Retry saving the session after a save failure. Returns true when a save was submitted. No automatic retry timer is used.",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(
                try_with(|app| app.retry_blocked_persistence())
                    .unwrap_or(false),
            )
        },
    )?;
    let fork_sink = shared.resume_sink();
    m.private_live_only_fn(
        "__start_fork_aside",
        &["task_id", "opts"],
        move |lua, (task_id, opts): (u64, Option<ForkAsideOpts>)| -> LuaResult<()> {
            let ForkAsideOpts { messages, title } = opts.unwrap_or_default();
            let messages: Vec<protocol::Message> = messages
                .iter()
                .flat_map(|messages| messages.sequence_values::<mlua::Value>())
                .map(|value| {
                    smelt_core::lua::lua_to_serde(lua, &value?).ok_or_else(|| {
                        LuaError::external("smelt.session.fork_aside: invalid message")
                    })
                })
                .collect::<LuaResult<_>>()?;
            let resolve = session_saved(fork_sink.clone(), task_id);
            let started = with(|app| app.fork_session_aside(messages, title, resolve.clone()))?;
            if let Err(error) = started {
                resolve(Err(error));
            }
            Ok(())
        },
    )?;
    let saved = LuaMod::extend(lua, smelt.get("sessions")?, "smelt.sessions", Tier::Host);
    saved.at(Home::Change).live_only_fn(
        "delete",
        "Delete the saved session with `id`. Returns `true`, or `nil, err` when the session cannot be deleted, such as the current one.",
        &["id"],
        |_, id: String| -> LuaResult<(Option<bool>, Option<String>)> {
            Ok(
                match with(|app| app.delete_session(&id))? {
                    Ok(()) => (Some(true), None),
                    Err(err) => (None, Some(err)),
                },
            )
        },
    )
}

/// Gives the task `task_id` the ID of the session that was saved for it, or why
/// none was.
fn session_saved(
    sink: smelt_core::lua::LuaResumeSink,
    task_id: u64,
) -> impl FnOnce(Result<String, String>) + Clone + Send {
    move |saved| {
        let saved = match saved {
            Ok(id) => serde_json::json!({ "id": id }),
            Err(error) => serde_json::json!({ "err": error }),
        };
        sink.resolve_json(task_id, saved)
    }
}

/// Spec for `smelt.engine.submit_command`.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.engine.CommandSpec")]
pub struct LuaCommandSpec {
    /// Command id, the `/name` without the slash.
    pub name: String,
    /// Prompt body sent as the user message.
    pub body: String,
    /// Transcript label. Defaults to `name`.
    pub display: Option<String>,
    /// Per-turn sampling and model overrides.
    pub overrides: Option<CommandOverrides>,
    /// Continue the most recent completed turn instead of queuing: start only
    /// while idle and when this matches `state().continuation_token`. The work
    /// elapsed timer then carries forward from that turn.
    pub continuation_token: Option<u64>,
}

fn custom_command(spec: LuaCommandSpec) -> super::custom_commands::CustomCommand {
    super::custom_commands::CustomCommand {
        display: spec.display.unwrap_or_else(|| spec.name.clone()),
        name: spec.name,
        body: spec.body,
        overrides: spec.overrides.unwrap_or_default(),
    }
}

fn register_viewers(lua: &Lua) -> LuaResult<()> {
    let m = LuaMod::internal(
        lua,
        "viewers",
        "What the user does in the UIs that show the session.",
        Tier::Host,
    )?;
    // What the user has open in one of them, such as a dialog or an unsent
    // prompt, or nil.
    m.private_live_only_fn("holds", &[], |_, ()| -> LuaResult<Option<String>> {
        with(|app| app.clients.viewers.holds().map(str::to_owned))
    })?;
    m.private_live_only_fn("idle_ms", &[], |_, ()| -> LuaResult<u64> {
        with(|app| app.user_idle().as_millis() as u64)
    })?;
    Ok(())
}

fn register_commands(lua: &Lua, smelt: &LuaTable) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("engine")?, "smelt.engine", Tier::Host);
    // Resumes the paused conversation with its command-scoped overrides,
    // without a user message. False when the token is stale, the session is
    // not paused, or busy work or a modal blocks execution.
    m.private_live_only_fn(
        "__resume_paused",
        &["token"],
        |_, token: u64| -> LuaResult<bool> { with(|app| app.resume_paused_turn(Some(token))) },
    )?;
    m.private_live_only_fn(
        "__prepare_command",
        &["display"],
        |lua, display: String| -> LuaResult<mlua::Function> {
            let preparation = with(|app| app.prepare_command(display))?
                .ok_or_else(|| mlua::Error::external("cannot queue command"))?;
            lua.create_function(move |_, spec: Option<LuaCommandSpec>| {
                with(|app| app.finish_command_preparation(&preparation, spec.map(custom_command)))
            })
        },
    )?;
    m.at(Home::Change).live_only_fn(
        "submit_command",
        "Start an agent turn from a Lua-defined custom command (`/name`). Queues behind the active turn when the agent is already running and returns `true`. With `spec.continuation_token`, starts only while idle and when the token matches the most recent completed turn, and returns `false` otherwise instead of queuing. See `smelt.engine.CommandSpec`.",
        &["spec"],
        |_, spec: LuaCommandSpec| -> LuaResult<bool> {
            let continuation_token = spec.continuation_token;
            let command = custom_command(spec);
            with(|app| match continuation_token {
                Some(token) => app.submit_custom_command_continuation(command, token),
                None => {
                    app.submit_custom_command(command);
                    true
                }
            })
        },
    )?;
    Ok(())
}

fn register_model(lua: &Lua, smelt: &LuaTable) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("model")?, "smelt.model", Tier::Host);
    m.at(Home::State).fn_(
        "status",
        "Return `{ current, requested, availability, reason?, providers, context_window }` for model selection. `availability` is `available`, `stale_catalog`, `unavailable`, `pending`, or `none`; unavailable reasons are stable snake-case strings. Each managed provider reports sanitized `authenticated`, `status`, `error`, `request_id`, `auth_revision`, and `desired_revision` fields. `context_window` reports the active model's context window probe as `{ status, error, desired_revision, observed_revision }`, where `status` is `ready`, `pending`, or `degraded`. No credential values are included.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            let Some(status) = try_with(|app| app.model_status_snapshot()) else {
                out.set("availability", "none")?;
                return Ok(out);
            };
            out.set("current", status.current)?;
            out.set("requested", status.requested)?;
            out.set("availability", status.availability)?;
            out.set("reason", status.reason)?;
            let provider_status = lua.create_table()?;
            for provider in status.providers {
                let row = lua.create_table()?;
                row.set("authenticated", provider.authenticated)?;
                row.set("status", provider.status)?;
                row.set("error", provider.error)?;
                row.set("request_id", provider.request_id)?;
                row.set("auth_revision", provider.auth_revision)?;
                row.set("desired_revision", provider.desired_revision)?;
                provider_status.set(provider.name, row)?;
            }
            out.set("providers", provider_status)?;
            let probe = status.context_window;
            let context_window = lua.create_table()?;
            context_window.set(
                "status",
                if probe.error.is_some() {
                    "degraded"
                } else if probe.desired_revision == probe.observed_revision {
                    "ready"
                } else {
                    "pending"
                },
            )?;
            context_window.set("error", probe.error)?;
            context_window.set("desired_revision", probe.desired_revision)?;
            context_window.set("observed_revision", probe.observed_revision)?;
            out.set("context_window", context_window)?;
            Ok(out)
        },
    )?;
    Ok(())
}

/// Options of `smelt.worktree.enter`.
#[derive(LuaOpts)]
#[lua(name = "smelt.worktree.EnterOpts")]
struct EnterOpts {
    /// Worktree name, normalized to a safe folder and branch name.
    name: String,
    /// Revision a new worktree starts from. Defaults to main, master, or HEAD.
    base: Option<String>,
}

fn register_worktree(lua: &Lua, smelt: &LuaTable, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "worktree",
        "Managed git worktrees that smelt creates under `smelt.settings.worktree_root`.",
        Tier::Host,
    )?;
    m.at(Home::Session).fn_(
        "dir",
        "Directory that holds the managed worktrees smelt creates from the current cwd, following `smelt.settings.worktree_root`. Returns `nil` outside a git repository or for an invalid root.",
        &[],
        |_, ()| -> LuaResult<Option<String>> {
            Ok(
                try_with(|app| app.worktree_paths()).and_then(
                    |(cwd, root)| {
                        smelt_worktree::managed_dir(&cwd, Some(&root))
                            .map(|dir| dir.to_string_lossy().into_owned())
                    },
                ),
            )
        },
    )?;
    let enter = Arc::clone(shared);
    m.private_live_only_fn(
        "__enter",
        &["opts"],
        move |_, opts: EnterOpts| -> LuaResult<u64> {
            let (cwd, root) = with(|app| app.worktree_paths())?;
            Ok(enter.start_blocking(move || {
                let name = opts.name.trim();
                if name.is_empty() {
                    return Err("worktree name is required".into());
                }
                let base = opts.base.as_deref().map(str::trim);
                let info = smelt_worktree::enter_or_create(
                    &cwd,
                    smelt_worktree::WorktreeSpec {
                        name: Some(name),
                        base: base.filter(|base| !base.is_empty()),
                        root: Some(&root),
                    },
                )?;
                LuaJson::new(serde_json::json!({
                    "name": info.name,
                    "branch": info.branch,
                    "path": info.path.display().to_string(),
                    "base": info.base,
                    "created": info.created,
                }))
            }))
        },
    )?;
    let list = Arc::clone(shared);
    m.private_live_only_fn("__list", &[], move |_, ()| -> LuaResult<u64> {
        let (cwd, root) = with(|app| app.worktree_paths())?;
        Ok(list.start_blocking(move || {
            let rows: Vec<_> = smelt_worktree::list_managed(&cwd, Some(&root))?
                .into_iter()
                .map(|info| {
                    serde_json::json!({
                        "name": info.name,
                        "branch": info.branch,
                        "path": info.path.display().to_string(),
                        "base": info.base,
                        "current": info.current,
                    })
                })
                .collect();
            LuaJson::new(rows)
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_test_support::wait;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rewind_page_cancellation_keeps_running_reader_capacity_and_skips_waiting_work() {
        let reserved = REWIND_PAGE_READERS.acquire().await.unwrap();
        let cancel = CancellationToken::new();
        let (started, start) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let worker_cancel = cancel.clone();
        let worker = tokio::spawn(run_rewind_page_read(worker_cancel, move |cancel| {
            started.send(()).unwrap();
            wait::receive("the release", &released);
            assert!(cancel.is_cancelled());
            Err("stopped".into())
        }));
        wait::finish("the read to start", start).await.unwrap();
        cancel.cancel();
        assert!(REWIND_PAGE_READERS.try_acquire().is_err());
        let called = Arc::new(AtomicBool::new(false));
        let observed = called.clone();
        let queued_cancel = CancellationToken::new();
        let queued = tokio::spawn(run_rewind_page_read(queued_cancel.clone(), move |_| {
            observed.store(true, Ordering::Release);
            Err("unexpected read".into())
        }));
        tokio::task::yield_now().await;
        queued_cancel.cancel();
        let queued = wait::finish("the cancelled read", queued).await;
        assert!(queued.unwrap().is_err());
        assert!(!called.load(Ordering::Acquire));
        release.send(()).unwrap();
        assert!(worker.await.unwrap().is_err());
        drop(reserved);
        assert_eq!(REWIND_PAGE_READERS.available_permits(), 2);
    }
}
