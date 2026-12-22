//! `smelt.session` bindings - current session metadata, turn list,
//! message reads, rewind, list / load / delete persisted sessions.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::host::LuaSession as _;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

static REWIND_PAGE_READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// A cancelled Lua task does not release capacity until its physical read exits.
async fn run_rewind_page_read(
    cancel: tokio_util::sync::CancellationToken,
    read: impl FnOnce(
            &tokio_util::sync::CancellationToken,
        ) -> Result<crate::app::history::RewindPage, String>
        + Send
        + 'static,
) -> Result<crate::app::history::RewindPage, String> {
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

fn delivery_note(event: protocol::DeliveryEvent, body: String) -> LuaResult<protocol::HistoryNote> {
    use protocol::{DeliveryEvent, HistoryNote};
    if body.len() > 65536 {
        return Err(LuaError::external("delivery body exceeds 64 KiB"));
    }
    if event == DeliveryEvent::Notice {
        if body.trim().is_empty() {
            return Err(LuaError::external("empty notice"));
        }
        return Ok(HistoryNote::notice(body));
    }
    for field in [
        Some(event.source_name()),
        event.job_id(),
        match &event {
            DeliveryEvent::Custom { topic, .. } => Some(topic.as_str()),
            _ => None,
        },
    ]
    .into_iter()
    .flatten()
    {
        if field.trim().is_empty() || field.len() > 256 || field.chars().any(char::is_control) {
            return Err(LuaError::external("delivery identifiers and labels must be nonempty, single-line and at most 256 bytes"));
        }
    }
    Ok(HistoryNote::delivery(event, body))
}

/// Options for `smelt.session.set_title`.
#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.session.SetTitleOpts")]
pub struct SetTitleOpts {
    /// Session slug. Defaults to one derived from the title.
    pub slug: Option<String>,
    /// History length the title belongs to, as `info().history_count`
    /// reported it. Defaults to the current length.
    pub history_count: Option<usize>,
}

/// Byte cap on the history a `messages` or `conversation` read with a
/// `limit` scans back through.
const HISTORY_TAIL_MAX_BYTES: usize = 1024 * 1024;

/// A saved session as `smelt.session.list` returns it.
#[derive(serde::Serialize)]
struct SessionEntry {
    id: String,
    title: Option<String>,
    slug: Option<String>,
    subtitle: Option<String>,
    cwd: Option<String>,
    project: Option<ProjectEntry>,
    worktree: Option<String>,
    /// The directory, or the worktree, the session ran in is gone.
    gone: bool,
    parent_id: Option<String>,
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
            cwd: meta.cwd,
            project,
            worktree: place.and_then(|(place, _)| place.worktree.clone()),
            gone: place.is_some_and(|(place, _)| !place.exists),
            parent_id: meta.parent_id,
            updated_at_ms: meta.updated_at_ms,
            created_at_ms: meta.created_at_ms,
            size_bytes: meta.text_bytes,
        }
    }
}

fn opt_field<T: mlua::FromLua>(table: &Option<mlua::Table>, key: &str) -> LuaResult<Option<T>> {
    match table {
        Some(table) => table.get::<Option<T>>(key),
        None => Ok(None),
    }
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

#[derive(serde::Serialize)]
struct ConversationRow {
    role: &'static str,
    content: String,
}

fn conversation_row(item: &protocol::HistoryItem) -> Option<ConversationRow> {
    let (role, content) = match item {
        protocol::HistoryItem::User { content, .. } => ("user", content),
        protocol::HistoryItem::Assistant(step) => ("assistant", step.content.as_ref()?),
        protocol::HistoryItem::System { .. }
        | protocol::HistoryItem::Summary { .. }
        | protocol::HistoryItem::Note(_) => return None,
    };
    Some(ConversationRow {
        role,
        content: content.text_content().into_owned(),
    })
}

/// Conversation rows of `history`, the last `limit` of them when set.
fn conversation_rows(
    history: &[protocol::HistoryItem],
    limit: Option<usize>,
) -> Vec<ConversationRow> {
    let _perf = smelt_perf::perf::begin("lua:session:conversation");
    let start = match limit.filter(|limit| *limit > 0) {
        Some(limit) => history
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, item)| conversation_row_kept(item))
            .nth(limit - 1)
            .map_or(0, |(index, _)| index),
        None => 0,
    };
    let rows: Vec<_> = history[start..]
        .iter()
        .filter_map(conversation_row)
        .collect();
    smelt_perf::perf::record_value(
        "lua:session:conversation_rows_scanned",
        (history.len() - start) as u64,
    );
    smelt_perf::perf::record_value("lua:session:conversation_rows_returned", rows.len() as u64);
    rows
}

fn conversation_row_kept(item: &protocol::HistoryItem) -> bool {
    matches!(
        item,
        protocol::HistoryItem::User { .. }
            | protocol::HistoryItem::Assistant(protocol::AssistantStep {
                content: Some(_),
                ..
            })
    )
}

fn role_name(role: &protocol::Role) -> &'static str {
    match role {
        protocol::Role::System => "system",
        protocol::Role::User => "user",
        protocol::Role::Assistant => "assistant",
        protocol::Role::Tool => "tool",
    }
}

/// A transcript message as `smelt.session.messages` returns it.
#[derive(serde::Serialize)]
struct MessageRow {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ToolCallRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
}

#[derive(serde::Serialize)]
struct ToolCallRow {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionCallRow,
}

#[derive(serde::Serialize)]
struct FunctionCallRow {
    name: String,
    arguments: String,
}

impl From<protocol::Message> for MessageRow {
    fn from(msg: protocol::Message) -> Self {
        Self {
            role: role_name(&msg.role),
            content: msg.content.map(|c| c.text_content().into_owned()),
            reasoning_content: msg.reasoning_content,
            tool_calls: msg.tool_calls.map(|calls| {
                calls
                    .into_iter()
                    .map(|call| ToolCallRow {
                        id: call.id,
                        kind: "function",
                        function: FunctionCallRow {
                            name: call.function.name,
                            arguments: call.function.arguments,
                        },
                    })
                    .collect()
            }),
            tool_call_id: msg.tool_call_id,
            is_error: msg.is_error,
        }
    }
}

/// The rows a session history read returns.
#[derive(Clone, Copy)]
enum HistoryRows {
    Conversation,
    Messages,
}

/// A `smelt.session.messages` or `conversation` read, run off the UI thread
/// when it needs storage.
struct HistoryRequest {
    history: smelt_session::live::HistoryRead,
    limit: Option<usize>,
    rows: HistoryRows,
}

impl HistoryRequest {
    fn read(self) -> Result<serde_json::Value, String> {
        let history = self.history.read()?;
        let rows = match self.rows {
            HistoryRows::Conversation => {
                serde_json::to_value(conversation_rows(&history, self.limit))
            }
            HistoryRows::Messages => {
                let transcript: Vec<_> = history
                    .into_iter()
                    .filter(|item| !matches!(item, protocol::HistoryItem::Note(_)))
                    .collect();
                let mut messages = protocol::history_to_messages(&transcript);
                if let Some(limit) = self.limit {
                    messages.drain(..messages.len().saturating_sub(limit));
                }
                let rows: Vec<MessageRow> = messages.into_iter().map(MessageRow::from).collect();
                serde_json::to_value(rows)
            }
        };
        rows.map_err(|err| err.to_string())
    }
}

struct HistoryTask(Option<HistoryRequest>);
impl mlua::UserData for HistoryTask {}

/// Capture a history read for `rows`. A read with `opts.limit` scans back
/// through at most `HISTORY_TAIL_MAX_BYTES` of history and keeps the last
/// `limit` rows; without one it reads the whole history. Returns the result
/// when it needs no storage, else a request for `__start_history`.
fn prepare_history(
    lua: &Lua,
    rows: HistoryRows,
    opts: Option<mlua::Table>,
) -> LuaResult<mlua::Value> {
    let limit = opt_field::<usize>(&opts, "limit")?.map(|limit| limit.max(1));
    let history = crate::lua::with_session_host(|host| match limit {
        Some(_) => host.session_history_tail_read(usize::MAX, Some(HISTORY_TAIL_MAX_BYTES)),
        None => Ok(host.session_history_range_read(0..host.session_history_len())),
    })?;
    let request = HistoryRequest {
        history: history.map_err(mlua::Error::RuntimeError)?,
        limit,
        rows,
    };
    if request.history.needs_storage() {
        return Ok(mlua::Value::UserData(
            lua.create_userdata(HistoryTask(Some(request)))?,
        ));
    }
    let result = match request.read() {
        Ok(rows) => serde_json::json!({ "rows": rows }),
        Err(err) => serde_json::json!({ "err": err }),
    };
    smelt_core::lua::value::from_json(lua, &result)
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("session")?, "smelt.session", Tier::UiHost);
    m.live_only_fn(
        "set_title",
        "Set the session title, update the task label and save the session. Read the title and slug with `info()`. `opts.slug` defaults to one derived from the title. `opts.history_count` ties the title to that history length, the `info().history_count` read when the turn it names was submitted, so a rewind past it restores the earlier title.",
        &["title", "opts"],
        |_, (title, opts): (String, Option<SetTitleOpts>)| -> LuaResult<()> {
            let opts = opts.unwrap_or_default();
            crate::lua::with_session_host(|host| {
                let slug = opts
                    .slug
                    .unwrap_or_else(|| smelt_buffer::text::slugify(&title));
                host.set_session_title(title, slug, opts.history_count);
            })?;
            Ok(())
        },
    )?;
    m.live_only_fn(
        "deliver",
        "Queue an event for the next model request, starting a turn if idle. Returns `true` or `false, reason`.\n\nPass `body` and `event` with the matching fields:\n\n- `custom`: `topic`, `label`\n- `agent_message`: `from`\n- `monitor_event`: `process_id`, `name`\n- `agent_waiting` or `agent_ended`: `agent_id`, `title`, plus `status` for `agent_ended`\n- `process_ended`: `process_id`, `termination`, optional `exit_code`. Only the transcript shows the output.\n- `notice`: no extra fields",
        &["spec"],
        |lua, spec: LuaTable| -> LuaResult<(bool, Option<String>)> {
            let body: String = spec.get("body")?;
            let json = smelt_core::lua::value::table_to_json(lua, &spec)?;
            let event = serde_json::from_value(json).map_err(LuaError::external)?;
            let note = delivery_note(event, body)?;
            let result = crate::lua::with_session_host(|host| host.enqueue_delivery(note))?;
            Ok((result.is_ok(), result.err().map(str::to_owned)))
        },
    )?;
    m.live_only_fn(
        "context_note",
        "Set or clear a named hidden model-visible context note. `context_note(name, text)` creates or replaces that note for future turns; `context_note(name, nil)` clears it. Named notes do not replace each other, so plugins can maintain independent steering state. UiHost-only.",
        &["name", "text", "opts"],
        |_, (name, text, _opts): (String, Option<String>, Option<mlua::Table>)| -> LuaResult<()> {
            let name = smelt_buffer::text::trim_whitespace(&name).to_owned();
            if name.is_empty() {
                return Err(LuaError::RuntimeError(
                    "smelt.session.context_note: name must be non-empty".into(),
                ));
            }
            crate::lua::try_with_session_host(|host| host.set_context_note(name, text));
            Ok(())
        },
    )?;
    m.private_live_only_fn(
        "__continue_archived",
        &["goal"],
        |_, goal: String| -> LuaResult<()> {
            crate::lua::with_session_host(|host| host.continue_with_archived_history(goal))?
                .map_err(mlua::Error::external)
        },
    )?;
    m.live_only_fn(
        "switch_cwd",
        "Request a coherent project-context transition. Relative paths resolve from the current cwd, and a leading `~` resolves from the runtime home. Lua project config, process and engine cwd, session metadata, prompt inputs, permissions, and watcher roots commit together. The transition is pending when this returns. Sequential model tool callbacks commit at tool completion before their result is released; concurrent model tool callbacks are rejected, and other callers commit when the event loop reaches an idle safe point. Returns `{ cwd }`, the resolved target, or `nil, err` when the path is not a usable directory.",
        &["path"],
        |lua, path: String| -> LuaResult<(Option<mlua::Table>, Option<String>)> {
            let path = std::path::PathBuf::from(smelt_buffer::text::trim_whitespace(&path));
            match crate::lua::with_session_host(|host| host.change_cwd(path))? {
                Ok(cwd) => {
                    let out = lua.create_table()?;
                    out.set("cwd", cwd)?;
                    Ok((Some(out), None))
                }
                Err(err) => Ok((None, Some(err))),
            }
        },
    )?;
    m.live_only_fn(
        "context_breakdown",
        "Measure the next-turn prompt inputs without making a model request. Returns ordered `sections` (`kind`, `name`, `bytes`), `tools` (`name`, `bytes`), `system_bytes`, `tool_bytes` (JSON array), `history_bytes` (model-visible message JSON), `message_count`, and `native`. Section kinds are `system`, `skills`, `instructions`, or `plugins`. Includes active Lua and MCP tools filtered for the current mode. Byte counts are not provider token counts; use approximately one token per four bytes. Native backends own additional hidden context not measured here. Explicitly materializes model-visible history, so call on demand rather than in render loops.",
        &[],
        |lua, ()| -> LuaResult<mlua::Value> {
            let breakdown = crate::lua::with_session_host(|host| host.context_breakdown())?
                .map_err(mlua::Error::runtime)?;
            smelt_core::lua::serde_to_lua(lua, &breakdown)
        },
    )?;
    m.declaration_fn(
        "info",
        "Return current session metadata as `{ id, title?, slug?, first_user_message?, parent_id?, created_at_ms, updated_at_ms, session_cwd?, artifact_dir, ephemeral, history_count, message_count, message_count_approximate, turn_count, tokens, worktree }`. `artifact_dir` is the absolute directory for artifacts the session owns, such as plans: `artifacts/<id>/` under the state directory, or a temporary directory removed at exit for an ephemeral session. `worktree` is `{ managed, project, branch, name, path }`. Live model, context and cost readings are in `status()`.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            let out = lua.create_table()?;
            if let Some(info) = crate::lua::try_with_session_host(|host| host.session_info()) {
                let info = info.map_err(mlua::Error::RuntimeError)?;
                out.set("id", info.id)?;
                out.set("artifact_dir", info.artifact_dir.display().to_string())?;
                out.set("ephemeral", info.ephemeral)?;
                out.set("title", info.title)?;
                out.set("slug", info.slug)?;
                out.set("first_user_message", info.first_user_message.as_deref())?;
                out.set("parent_id", info.parent_id)?;
                out.set("created_at_ms", info.created_at_ms)?;
                out.set("updated_at_ms", info.updated_at_ms)?;
                out.set("session_cwd", info.session_cwd)?;
                out.set("history_count", info.history_count)?;
                out.set("message_count", info.message_count)?;
                out.set(
                    "message_count_approximate",
                    info.message_count_approximate,
                )?;
                out.set("turn_count", info.turn_count)?;
                out.set("tokens", usage_to_lua(lua, &info.usage)?)?;

                let worktree = lua.create_table()?;
                worktree.set("managed", info.managed_worktree)?;
                worktree.set("project", info.project)?;
                worktree.set("branch", info.branch)?;
                worktree.set("name", info.worktree)?;
                worktree.set("path", info.worktree_path)?;
                out.set("worktree", worktree)?;
            }
            Ok(out)
        },
    )?;
    m.declaration_fn(
        "resume_argv",
        "Return the command that reopens this session, such as `{ \"smelt\", \"--resume\", id }`, or `nil` while there is nothing to resume: the session is ephemeral or empty. Resuming restores the session's model, mode and reasoning effort. The program is `smelt` when that name on `PATH` runs this binary, else the binary's path. Quote it for a shell with `smelt.shell.join`.",
        &[],
        |_, ()| {
            Ok(crate::lua::try_with_session_host(|host| host.session_resume_argv()).flatten())
        },
    )?;
    m.private_live_only_fn(
        "__prepare_messages",
        &["opts"],
        |lua, opts: Option<mlua::Table>| prepare_history(lua, HistoryRows::Messages, opts),
    )?;
    m.private_live_only_fn(
        "__prepare_conversation",
        &["opts"],
        |lua, opts: Option<mlua::Table>| prepare_history(lua, HistoryRows::Conversation, opts),
    )?;
    let history_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_history",
        &["task_id", "request"],
        move |_, (task_id, request): (u64, mlua::Value)| -> LuaResult<()> {
            let request = request
                .as_userdata()
                .ok_or_else(|| mlua::Error::RuntimeError("expected history request".into()))?
                .borrow_mut::<HistoryTask>()?
                .0
                .take()
                .ok_or_else(|| {
                    mlua::Error::RuntimeError("history request already started".into())
                })?;
            history_sink
                .clone()
                .spawn_blocking_resolve(task_id, move || match request.read() {
                    Ok(rows) => serde_json::json!({ "rows": rows }),
                    Err(err) => serde_json::json!({ "err": err }),
                });
            Ok(())
        },
    )?;
    struct RewindPageTask(Option<crate::app::history::RewindPageRequest>);
    impl mlua::UserData for RewindPageTask {}

    m.private_live_only_fn(
        "__prepare_turns",
        &["before"],
        |lua, before: Option<usize>| -> LuaResult<mlua::Value> {
            let request = crate::lua::with_session_host(|host| host.rewind_page_request(before))?;
            if request.needs_storage() {
                Ok(mlua::Value::UserData(
                    lua.create_userdata(RewindPageTask(Some(request)))?,
                ))
            } else {
                let page = request.read().map_err(mlua::Error::RuntimeError)?;
                smelt_core::lua::serde_to_lua(lua, &page)
            }
        },
    )?;
    let rewind_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_turns",
        &["task_id", "request"],
        move |_, (task_id, request): (u64, mlua::Value)| -> LuaResult<()> {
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
            let sink = rewind_sink.clone();
            tokio::spawn(async move {
                let result = run_rewind_page_read(cancel.clone(), move |cancel| {
                    request.read_cancellable(&|| cancel.is_cancelled())
                })
                .await;
                if !cancel.is_cancelled() {
                    sink.resolve_json(
                        task_id,
                        match result {
                            Ok(page) => serde_json::json!({ "page": page }),
                            Err(error) => serde_json::json!({ "err": error }),
                        },
                    );
                }
            });
            Ok(())
        },
    )?;
    m.live_only_fn(
        "rewind_to",
        "Rewind the session to the user turn at `history_idx`, a `turns()` coordinate, putting that turn's text back in the prompt. Stored targets prepare in the background and apply only if the session and draft remain unchanged. `opts.restore_vim_insert = true` re-enters vim insert mode after the rewind.",
        &["history_idx", "opts"],
        |_, (history_idx, opts): (usize, Option<mlua::Table>)| -> LuaResult<()> {
            let restore_vim_insert = opts
                .and_then(|t| t.get::<bool>("restore_vim_insert").ok())
                .unwrap_or(false);
            crate::lua::with_session_host(|host| {
                host.rewind_to_history(history_idx, restore_vim_insert);
            })?;
            Ok(())
        },
    )?;
    m.live_only_fn(
        "rewind_active_turn_if_clean",
        "Cancel and rewind the active user turn only before output starts and with no queued input. Returns whether the rewind was accepted. `opts.restore_vim_insert = true` re-enters Vim Insert mode.",
        &["opts"],
        |_, opts: Option<mlua::Table>| -> LuaResult<bool> {
            let restore_vim_insert = opts
                .and_then(|t| t.get::<bool>("restore_vim_insert").ok())
                .unwrap_or(false);
            crate::lua::with_session_host(|host| {
                host.rewind_active_user_turn_if_no_output(restore_vim_insert)
            })
        },
    )?;
    let list_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_list",
        &["task_id"],
        move |_, task_id: u64| -> LuaResult<()> {
            let (storage, current_id, (cwd, root)) = crate::lua::with_session_host(|host| {
                (
                    host.session_storage(),
                    host.session_id(),
                    host.worktree_paths(),
                )
            })?;
            list_sink.clone().spawn_blocking_resolve(task_id, move || {
                match storage.list_all_sessions() {
                    Ok(sessions) => {
                        let mut places = smelt_worktree::Placer::new(&cwd, Some(&root));
                        let entries: Vec<SessionEntry> = sessions
                            .into_iter()
                            .filter(|meta| meta.id != current_id)
                            .map(|meta| SessionEntry::new(meta, &mut places))
                            .collect();
                        serde_json::json!({ "entries": entries })
                    }
                    Err(error) => serde_json::json!({ "err": error.to_string() }),
                }
            });
            Ok(())
        },
    )?;
    m.live_only_fn(
        "retry_persistence",
        "Retry saving the session after a save failure. Returns true when a save was submitted. No automatic retry timer is used.",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(
                crate::lua::try_with_session_host(|host| host.retry_blocked_persistence())
                    .unwrap_or(false),
            )
        },
    )?;
    m.live_only_fn(
        "load",
        "Request a UI switch to saved session `id`. Reads and prepares persisted state in the background, then resets transient state when the destination is ready.",
        &["id"],
        |_, id: String| -> LuaResult<()> { crate::lua::with_session_host(|host| host.request_session_load(&id)) },
    )?;
    m.private_fn("__load_now", &["id"], |_, id: String| -> LuaResult<()> {
        crate::lua::with_session_host(|host| host.load_session_by_id_now(&id))
    })?;
    m.fn_(
        "text",
        "Return the searchable conversation text of session `id`: user input, assistant replies and compaction summaries. Tool output, reasoning and status rows are excluded. Returns `nil` when the session is missing.",
        &["id"],
        |_, id: String| -> LuaResult<Option<String>> {
            crate::lua::with_session_host(|host| host.session_conversation_text(&id))
        },
    )?;
    let search_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_search",
        &["task_id", "query"],
        move |_, (task_id, query): (u64, String)| -> LuaResult<()> {
            let storage = crate::lua::with_session_host(|host| host.session_storage())?;
            search_sink
                .clone()
                .spawn_blocking_resolve(task_id, move || match storage.search_matches(&query) {
                    Ok(matches) => serde_json::json!({ "matches": matches }),
                    Err(error) => serde_json::json!({ "err": error.to_string() }),
                });
            Ok(())
        },
    )?;
    m.live_only_fn(
        "clear_preview",
        "Cancel a pending session preview and release the viewport bound by `smelt.session.render_preview_into` on `win`. Does nothing for an unbound window. Set the buffer contents separately to show an empty state.",
        &["win"],
        |_, (win,): (super::win::LuaWin,)| {
            crate::lua::with_session_host(|host| host.clear_session_preview(win.id))
        },
    )?;
    m.fn_(
        "render_preview_into",
        "Bind persisted session `id` to `opts.buf` and `opts.win` as a virtualized transcript preview. `opts.width` controls wrapping; `opts.height` is the viewport height; a new binding opens at the tail, or at the last literal `opts.query` match in history item `opts.history_idx` (zero-based). Resize refreshes preserve its viewport; `opts.updated_at_ms` identifies cached session revisions. Once bound, wheel and scrollbar navigation use the same stateful viewport projection as the open transcript. Returns `{ status = 'ready', total_rows, scroll_top, row_base, materialized_rows }`, `{ status = 'pending' }` while the background preview service reads persisted content, or `{ status = 'unavailable', reason }` when persisted content cannot be read.",
        &["id", "opts"],
        |lua, (id, opts): (String, mlua::Table)| -> LuaResult<Option<mlua::Table>> {
            let _perf = smelt_perf::perf::begin("session:render_preview_into");
            let buf: super::buf::LuaBuf = opts.get("buf")?;
            let win = opts.get::<Option<super::win::LuaWin>>("win").ok().flatten();
            let width = opts
                .get::<u16>("width")
                .ok()
                .filter(|w| *w > 0)
                .unwrap_or(80);
            let height = opts
                .get::<u16>("height")
                .ok()
                .filter(|h| *h > 0)
                .unwrap_or(1);
            let cache_key_hint = opts
                .get::<u64>("updated_at_ms")
                .ok()
                .map(|ts| format!("{id}:{ts}"));

            let mut cache_key = cache_key_hint.unwrap_or_else(|| id.clone());
            let search = opts.get::<Option<usize>>("history_idx")?
                .zip(opts.get::<Option<String>>("query")?)
                .filter(|(_, query)| !query.is_empty());
            // Keep the tail and at most one search window per session revision.
            if search.is_some() {
                cache_key.push_str(":match");
            }
            let outcome = crate::lua::with_session_host(|host| {
                let _perf = smelt_perf::perf::begin("session:render_preview_into:app");
                host.render_session_preview(
                    crate::app::session_preview::SessionPreviewRender {
                        id,
                        cache_key,
                        search,
                        width,
                        height,
                        buffer: buf.id,
                        window: win.map(|win| win.id),
                    },
                )
            })?;
            let out = lua.create_table()?;
            match outcome {
                crate::app::session_preview::SessionPreviewRenderOutcome::Ready(rows) => {
                    out.set("status", "ready")?;
                    out.set("total_rows", rows.total_rows)?;
                    out.set("scroll_top", rows.clamped_scroll)?;
                    out.set("row_base", rows.row_base)?;
                    out.set("materialized_rows", rows.materialized_rows)?;
                }
                crate::app::session_preview::SessionPreviewRenderOutcome::Pending => {
                    out.set("status", "pending")?;
                }
                crate::app::session_preview::SessionPreviewRenderOutcome::Unavailable => {
                    smelt_perf::perf::record_value(
                        "session:render_preview_into:pending_without_request",
                        1,
                    );
                    out.set("status", "unavailable")?;
                    out.set("reason", "persisted content could not be loaded")?;
                }
            }
            Ok(Some(out))
        },
    )?;
    m.live_only_fn(
        "delete",
        "Delete the saved session with `id`. Returns `true`, or `nil, err` when the session cannot be deleted, such as the current one.",
        &["id"],
        |_, id: String| -> LuaResult<(Option<bool>, Option<String>)> {
            Ok(
                match crate::lua::with_session_host(|host| host.delete_session(&id))? {
                    Ok(()) => (Some(true), None),
                    Err(err) => (None, Some(err)),
                },
            )
        },
    )?;
    m.live_only_fn(
        "fork",
        "Fork the current session: clone its messages into a new session id and switch to it. Useful for branching off an experiment without losing the original timeline.",
        &[],
        |_, ()| -> LuaResult<()> { crate::lua::with_session_host(|host| host.fork_session()) },
    )?;
    let fork_sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_fork_aside",
        &["task_id", "messages", "title"],
        move |lua,
              (task_id, messages, title): (u64, Option<mlua::Table>, Option<String>)|
              -> LuaResult<()> {
            let messages: Vec<protocol::Message> = messages
                .iter()
                .flat_map(|messages| messages.sequence_values::<mlua::Value>())
                .map(|value| {
                    smelt_core::lua::lua_to_serde(lua, &value?).ok_or_else(|| {
                        LuaError::external("smelt.session.fork_aside: invalid message")
                    })
                })
                .collect::<LuaResult<_>>()?;
            let sink = fork_sink.clone();
            let resolve = move |result: Result<String, String>| {
                let result = match result {
                    Ok(id) => serde_json::json!({ "id": id }),
                    Err(error) => serde_json::json!({ "err": error }),
                };
                sink.resolve_json(task_id, result)
            };
            let started = crate::lua::with_session_host(|host| {
                host.fork_session_aside(messages, title, resolve.clone())
            })?;
            if let Err(error) = started {
                resolve(Err(error));
            }
            Ok(())
        },
    )?;
    m.live_only_fn(
        "reset",
        "Cancel any in-flight agent and clear the session to a blank slate. Logs an `agent_stop` event with reason `user_cancel_and_clear`.",
        &[],
        |_, ()| -> LuaResult<()> {
            protocol::log::entry(
                protocol::log::Level::Info,
                "agent_stop",
                &serde_json::json!({ "reason": "user_cancel_and_clear" }),
            );
            crate::lua::with_session_host(|host| host.reset_session())?;
            Ok(())
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    // Capacity assertions need exclusive access to the shared reader pool.
    static PAGE_READER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn parked_lua_tasks_keep_typing_and_targeted_resume_responsive() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_vim(false)
            .build();
        app.run_lua_result(
            r#"
            parked = 0
            external_ids = {}
            for i = 1, 8192 do
                smelt.spawn(function()
                    resumed = smelt.task.external(function(id)
                        external_ids[i] = id
                        parked = parked + 1
                    end)
                end)
            end
        "#,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while app.eval_lua::<usize>("return parked").unwrap() != 8192 {
            assert!(std::time::Instant::now() < deadline);
            app.feed_one(crate::event_source::SourceEvent::LuaWakeup);
        }
        for key in [
            crossterm::event::KeyCode::Char('x'),
            crossterm::event::KeyCode::F(3),
            crossterm::event::KeyCode::F(3),
            crossterm::event::KeyCode::F(12),
            crossterm::event::KeyCode::F(12),
        ] {
            let started = std::time::Instant::now();
            app.press(key);
            app.render_unsettled_silent();
            assert!(started.elapsed() < Duration::from_millis(250));
        }
        assert_eq!(app.state().prompt_text, "x");
        let started = std::time::Instant::now();
        app.run_lua_result("smelt.task.resume(external_ids[#external_ids], 'targeted result')")
            .unwrap();
        app.feed_one(crate::event_source::SourceEvent::LuaWakeup);
        assert_eq!(
            app.eval_lua::<String>("return resumed").unwrap(),
            "targeted result"
        );
        assert!(started.elapsed() < Duration::from_millis(250));
        app.assert_invariants();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rewind_page_cancellation_keeps_running_reader_capacity_and_skips_waiting_work() {
        let _guard = PAGE_READER_TEST_LOCK.lock().await;
        let reserved = REWIND_PAGE_READERS.acquire().await.unwrap();
        let cancel = CancellationToken::new();
        let (started, start) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let worker_cancel = cancel.clone();
        let worker = tokio::spawn(run_rewind_page_read(worker_cancel, move |cancel| {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(cancel.is_cancelled());
            Err("stopped".into())
        }));
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();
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
        assert!(tokio::time::timeout(Duration::from_secs(1), queued)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(!called.load(Ordering::Acquire));
        release.send(()).unwrap();
        assert!(worker.await.unwrap().is_err());
        drop(reserved);
        assert_eq!(REWIND_PAGE_READERS.available_permits(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_lua_rewind_pages_wait_off_ui_and_cancel_without_consuming_capacity() {
        let _guard = PAGE_READER_TEST_LOCK.lock().await;
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_vim(false)
            .build();
        app.ensure_writer_ready();
        for text in ["first user", "second user"] {
            app.tui.stage_request_history_item(
                protocol::HistoryItem::user(protocol::Content::text(text)),
                Some(smelt_core::Block::User {
                    text: text.into(),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                }),
            );
        }
        // Both turns precede the checkpoint, so a resume keeps them only in storage.
        app.tui
            .session_set_checkpoint(Some(smelt_session::ContextCheckpoint {
                kind: "compaction".into(),
                summary: "summary".into(),
                first_live_index: 2,
                ..Default::default()
            }));
        app.save_session_and_flush();
        let id = app.session_snapshot().id.clone();
        assert!(app.load_session_by_id(&id));
        let reserved = REWIND_PAGE_READERS.acquire_many(2).await.unwrap();
        app.run_lua_result(
            r#"
            pages_returned = 0
            page_tasks = {}
            for i = 1, 32 do
                page_tasks[i] = smelt.spawn(function()
                    smelt.session.turns()
                    pages_returned = pages_returned + 1
                end)
            end
        "#,
        )
        .unwrap();
        app.feed_one(crate::event_source::SourceEvent::LuaWakeup);
        tokio::task::yield_now().await;
        app.type_text("draft while pages wait");
        assert_eq!(app.state().prompt_text, "draft while pages wait");
        assert_eq!(app.eval_lua::<usize>("return pages_returned").unwrap(), 0);
        app.run_lua_result("for _, task in ipairs(page_tasks) do task:remove() end")
            .unwrap();
        app.feed_one(crate::event_source::SourceEvent::LuaWakeup);
        drop(reserved);
        app.run_lua_result(
            r#"
            smelt.spawn(function()
                local page = smelt.session.turns()
                page_label = page.turns[1].label
                pages_returned = pages_returned + 1
            end)
        "#,
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while app.eval_lua::<usize>("return pages_returned").unwrap() == 0 {
                app.feed_one(crate::event_source::SourceEvent::LuaWakeup);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(app.eval_lua::<usize>("return pages_returned").unwrap(), 1);
        assert_eq!(
            app.eval_lua::<String>("return page_label").unwrap(),
            "first user"
        );
        app.assert_invariants();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_lua_conversation_reads_in_a_task() {
        let mut app = crate::app::test_harness::TestApp::builder()
            .with_vim(false)
            .build();
        app.ensure_writer_ready();
        for text in ["first user", "second user"] {
            app.tui.stage_request_history_item(
                protocol::HistoryItem::user(protocol::Content::text(text)),
                Some(smelt_core::Block::User {
                    text: text.into(),
                    image_labels: Vec::new(),
                    command: false,
                    sent_at_ms: None,
                }),
            );
        }
        app.save_session_and_flush();
        let id = app.session_snapshot().id.clone();
        assert!(app.load_session_by_id(&id));
        app.run_lua_result(
            r#"
            smelt.spawn(function()
                local all = smelt.session.conversation()
                local last = smelt.session.conversation({ limit = 1 })
                read = all[1].content .. "," .. all[2].content .. "|" .. last[1].content .. "|" .. #last
            end)
        "#,
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while app
                .eval_lua::<Option<String>>("return read")
                .unwrap()
                .is_none()
            {
                app.feed_one(crate::event_source::SourceEvent::LuaWakeup);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            app.eval_lua::<String>("return read").unwrap(),
            "first user,second user|second user|1"
        );
    }
}
