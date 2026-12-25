//! `smelt.session` and `smelt.sessions` bindings that need the terminal UI:
//! control, title, rewind, fork, and loading, previewing or deleting saved
//! sessions.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::index::LuaIndex;
use smelt_core::lua::module::LuaMod;
use smelt_core::lua::LuaJson;
use std::sync::Arc;

static REWIND_PAGE_READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// A cancelled Lua task does not release capacity until its physical read exits.
async fn run_rewind_page_read(
    cancel: tokio_util::sync::CancellationToken,
    read: impl FnOnce(
            &tokio_util::sync::CancellationToken,
        ) -> Result<crate::app::rewind::RewindPage, String>
        + Send
        + 'static,
) -> Result<crate::app::rewind::RewindPage, String> {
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
pub struct SetTitleOpts {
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

/// Options of the `smelt.session` rewind functions.
#[derive(LuaOpts)]
#[lua(name = "smelt.session.RewindOpts")]
struct RewindOpts {
    /// Enter Vim Insert mode after the rewind. Defaults to false.
    restore_vim_insert: Option<bool>,
}

/// Options of `smelt.sessions.render_preview`.
#[derive(LuaOpts)]
#[lua(name = "smelt.sessions.PreviewOpts")]
struct PreviewOpts {
    /// Buffer that receives the rows.
    buf: super::buf::LuaBuf,
    /// Window that shows the buffer. Wheel and scrollbar then page through the whole transcript.
    win: Option<super::win::LuaWin>,
    /// Wrap width in cells. Defaults to 80.
    width: Option<u16>,
    /// Viewport height in rows. Defaults to 1.
    height: Option<u16>,
    /// Session revision, for the cache.
    updated_at_ms: Option<u64>,
    /// Open at the last literal match of this text in history item `history_index`. Without it, a new binding opens at the tail.
    query: Option<String>,
    /// History item of the match, as `smelt.sessions.search` returns it.
    history_index: Option<LuaIndex>,
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("session")?, "smelt.session", Tier::UiHost);
    let saved = LuaMod::extend(lua, smelt.get("sessions")?, "smelt.sessions", Tier::UiHost);
    m.live_only_fn(
        "control",
        "Return whether local control is active. Pass a boolean to override the control setting until smelt exits, as with `/control on` or `/control off`.",
        &["enabled"],
        |_, enabled: Option<bool>| -> LuaResult<bool> {
            if enabled.is_some() { smelt_core::lua::require_local()?; }
            crate::lua::with_app(|app| app.session_control(enabled))
        },
    )?;
    m.live_only_fn(
        "accept_messages",
        "Accept messages that other agents send with the `message` of a `smelt.sessions` handle, even while local control is off. Lasts until this is called with `false` or smelt exits.",
        &["accept"],
        |_, accept: bool| -> LuaResult<()> {
            smelt_core::lua::require_local()?;
            crate::lua::with_app(|app| app.accept_messages(accept))
        },
    )?;
    m.live_only_fn(
        "set_title",
        "Set the session title, update the task label and save the session. Read the title and slug with `info()`. `opts.slug` defaults to one derived from the title. `opts.history_count` ties the title to that history length, the `info().history_count` read when the turn it names was submitted, so a rewind past it restores the earlier title.",
        &["title", "opts"],
        |_, (title, opts): (String, Option<SetTitleOpts>)| -> LuaResult<()> {
            let opts = opts.unwrap_or_default();
            crate::lua::with_app(|app| {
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
            crate::lua::try_with_app(|app| app.set_context_note(name, text));
            Ok(())
        },
    )?;
    m.private_live_only_fn(
        "__continue_archived",
        &["goal"],
        |_, goal: String| -> LuaResult<()> {
            crate::lua::with_app(|app| app.continue_with_archived_history(goal))?
                .map_err(mlua::Error::external)
        },
    )?;
    m.live_only_fn(
        "switch_cwd",
        "Request a coherent project-context transition. Relative paths resolve from the current cwd, and a leading `~` resolves from the runtime home. Lua project config, process and engine cwd, session metadata, prompt inputs, permissions, and watcher roots commit together. The transition is pending when this returns. Sequential model tool callbacks commit at tool completion before their result is released; concurrent model tool callbacks are rejected, and other callers commit when the event loop reaches an idle safe point. Returns `{ cwd }`, the resolved target, or `nil, err` when the path is not a usable directory.",
        &["path"],
        |lua, path: String| -> LuaResult<(Option<mlua::Table>, Option<String>)> {
            smelt_core::lua::require_local()?;
            let path = std::path::PathBuf::from(smelt_buffer::text::trim_whitespace(&path));
            match crate::lua::with_app(|app| app.change_cwd(path))? {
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
        "Measure the next-turn prompt inputs without making a model request. Returns ordered `sections` (`kind`, `name`, `bytes`), `tools` (`name`, `bytes`), `system_bytes`, `tool_bytes` (JSON array), `history_bytes` (model-visible message JSON), `message_count`, and `native`. Section kinds are `system`, `skills`, `instructions`, `plugins`, or `mcp`. Includes active Lua and MCP tools filtered for the current mode. Byte counts are not provider token counts; use approximately one token per four bytes. Native backends own additional hidden context not measured here. Explicitly materializes model-visible history, so call on demand rather than in render loops.",
        &[],
        |lua, ()| -> LuaResult<mlua::Value> {
            let breakdown = crate::lua::with_app(|app| app.context_breakdown())?
                .map_err(mlua::Error::runtime)?;
            smelt_core::lua::serde_to_lua(lua, &breakdown)
        },
    )?;
    m.declaration_fn(
        "resume_argv",
        "Return the command that reopens this session, such as `{ \"smelt\", \"--resume\", id }`, or `nil` while there is nothing to resume: the session is ephemeral or empty. Resuming restores the session's model, mode and reasoning effort. The program is `smelt` when that name on `PATH` runs this binary, else the binary's path. Quote it for a shell with `smelt.shell.join`.",
        &[],
        |_, ()| {
            Ok(crate::lua::try_with_app(|app| app.conversation.resume_argv()).flatten())
        },
    )?;
    struct RewindPageTask(Option<crate::app::rewind::RewindPageRequest>);
    impl mlua::UserData for RewindPageTask {}

    m.private_live_only_fn(
        "__prepare_rewind_points",
        &["before"],
        |lua, before: Option<LuaIndex>| -> LuaResult<mlua::Value> {
            let before = before.map(|index| index.0);
            let request = crate::lua::with_app(|app| app.rewind_page_request(before))?;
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
    let turns = Arc::clone(&shared.core);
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
    let messages = Arc::clone(&shared.core);
    m.private_live_only_fn(
        "__message_image",
        &["history_index", "index"],
        move |_, (message, index): (LuaIndex, LuaIndex)| -> LuaResult<u64> {
            let read = crate::lua::with_app(|app| {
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
        "rewind_to",
        "Rewind the session to the user turn at `history_index`, as `rewind_points()` returns it, putting that turn's text back in the prompt. Stored targets prepare in the background and apply only if the session and draft remain unchanged.",
        &["history_index", "opts"],
        |_, (history_index, opts): (LuaIndex, Option<RewindOpts>)| -> LuaResult<()> {
            let restore_vim_insert = opts
                .and_then(|opts| opts.restore_vim_insert)
                .unwrap_or(false);
            crate::lua::with_app(|app| {
                app.rewind_to_history_index(Some(history_index.0), restore_vim_insert);
            })?;
            Ok(())
        },
    )?;
    m.live_only_fn(
        "rewind_active_turn_if_clean",
        "Cancel and rewind the active user turn only before output starts and with no queued input. Returns whether the rewind was accepted.",
        &["opts"],
        |_, opts: Option<RewindOpts>| -> LuaResult<bool> {
            let restore_vim_insert = opts
                .and_then(|opts| opts.restore_vim_insert)
                .unwrap_or(false);
            crate::lua::with_app(|app| {
                app.rewind_active_user_turn_if_no_output(restore_vim_insert)
            })
        },
    )?;
    m.live_only_fn(
        "retry_persistence",
        "Retry saving the session after a save failure. Returns true when a save was submitted. No automatic retry timer is used.",
        &[],
        |_, ()| -> LuaResult<bool> {
            Ok(
                crate::lua::try_with_app(|app| app.retry_blocked_persistence())
                    .unwrap_or(false),
            )
        },
    )?;
    saved.live_only_fn(
        "load",
        "Request a UI switch to saved session `id`. Reads and prepares persisted state in the background, then resets transient state when the destination is ready.",
        &["id"],
        |_, id: String| -> LuaResult<()> { crate::lua::with_app(|app| app.request_session_load(&id)) },
    )?;
    saved.private_fn("__load_now", &["id"], |_, id: String| -> LuaResult<()> {
        crate::lua::with_app(|app| {
            app.load_session_by_id(&id);
        })
    })?;
    saved.live_only_fn(
        "clear_preview",
        "Cancel a pending session preview and release the viewport bound by `smelt.sessions.render_preview` on `win`. Does nothing for an unbound window. Set the buffer contents separately to show an empty state.",
        &["win"],
        |_, (win,): (super::win::LuaWin,)| {
            crate::lua::with_app(|app| app.clear_session_preview(win.id))
        },
    )?;
    saved.fn_(
        "render_preview",
        "Show saved session `id` as a virtualized transcript preview. Resize refreshes preserve its viewport. Returns `{ status = 'ready', total_rows, scroll_top, row_base, materialized_rows }`, `{ status = 'pending' }` while the background preview service reads persisted content, or `{ status = 'unavailable', reason }` when persisted content cannot be read.",
        &["id", "opts"],
        |lua, (id, opts): (String, PreviewOpts)| -> LuaResult<Option<mlua::Table>> {
            let _perf = smelt_perf::perf::begin("sessions:render_preview");
            let width = opts.width.filter(|w| *w > 0).unwrap_or(80);
            let height = opts.height.filter(|h| *h > 0).unwrap_or(1);
            let mut cache_key = match opts.updated_at_ms {
                Some(ts) => format!("{id}:{ts}"),
                None => id.clone(),
            };
            let search = opts
                .history_index
                .map(|index| index.0)
                .zip(opts.query)
                .filter(|(_, query)| !query.is_empty());
            // Keep the tail and at most one search window per session revision.
            if search.is_some() {
                cache_key.push_str(":match");
            }
            let outcome = crate::lua::with_app(|app| {
                let _perf = smelt_perf::perf::begin("sessions:render_preview:app");
                app.render_session_preview(crate::app::session_preview::SessionPreviewRender {
                        id,
                        cache_key,
                        search,
                        width,
                        height,
                        buffer: opts.buf.id,
                        window: opts.win.map(|win| win.id),
                    })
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
                        "sessions:render_preview:pending_without_request",
                        1,
                    );
                    out.set("status", "unavailable")?;
                    out.set("reason", "persisted content could not be loaded")?;
                }
            }
            Ok(Some(out))
        },
    )?;
    saved.live_only_fn(
        "delete",
        "Delete the saved session with `id`. Returns `true`, or `nil, err` when the session cannot be deleted, such as the current one.",
        &["id"],
        |_, id: String| -> LuaResult<(Option<bool>, Option<String>)> {
            Ok(
                match crate::lua::with_app(|app| app.delete_session(&id))? {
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
        |_, ()| -> LuaResult<()> { crate::lua::with_app(|app| app.fork_session()) },
    )?;
    let fork_sink = shared.core.resume_sink();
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
            let sink = fork_sink.clone();
            let resolve = move |result: Result<String, String>| {
                let result = match result {
                    Ok(id) => serde_json::json!({ "id": id }),
                    Err(error) => serde_json::json!({ "err": error }),
                };
                sink.resolve_json(task_id, result)
            };
            let started = crate::lua::with_app(|app| {
                app.fork_session_aside(messages, title, resolve.clone())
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
            crate::lua::with_app(|app| app.reset_session())?;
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
        let deadline = smelt_test_support::wait::deadline();
        while app.eval_lua::<usize>("return parked").unwrap() != 8192 {
            assert!(std::time::Instant::now() < deadline);
            app.feed_one(crate::app::test_harness::SourceEvent::LuaWakeup);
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
        app.feed_one(crate::app::test_harness::SourceEvent::LuaWakeup);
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
            wait.recv_timeout(smelt_test_support::wait::WATCHDOG)
                .unwrap();
            assert!(cancel.is_cancelled());
            Err("stopped".into())
        }));
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, start)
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
        assert!(
            tokio::time::timeout(smelt_test_support::wait::WATCHDOG, queued)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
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
                    smelt.session.rewind_points()
                    pages_returned = pages_returned + 1
                end)
            end
        "#,
        )
        .unwrap();
        app.feed_one(crate::app::test_harness::SourceEvent::LuaWakeup);
        tokio::task::yield_now().await;
        app.type_text("draft while pages wait");
        assert_eq!(app.state().prompt_text, "draft while pages wait");
        assert_eq!(app.eval_lua::<usize>("return pages_returned").unwrap(), 0);
        app.run_lua_result("for _, task in ipairs(page_tasks) do task:remove() end")
            .unwrap();
        app.feed_one(crate::app::test_harness::SourceEvent::LuaWakeup);
        drop(reserved);
        app.run_lua_result(
            r#"
            smelt.spawn(function()
                local page = smelt.session.rewind_points()
                page_label = page.turns[1].label
                pages_returned = pages_returned + 1
            end)
        "#,
        )
        .unwrap();
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            while app.eval_lua::<usize>("return pages_returned").unwrap() == 0 {
                app.feed_one(crate::app::test_harness::SourceEvent::LuaWakeup);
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
                local session = smelt.sessions.current()
                local all = session:conversation().rows
                local last = session:messages({ limit = 1 }).rows
                read = all[1].text .. "," .. all[2].text .. "|" .. last[1].text .. "|" .. #last
            end)
        "#,
        )
        .unwrap();
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            while app
                .eval_lua::<Option<String>>("return read")
                .unwrap()
                .is_none()
            {
                app.feed_one(crate::app::test_harness::SourceEvent::LuaWakeup);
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
