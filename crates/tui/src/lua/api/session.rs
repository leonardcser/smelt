//! `smelt.session` and `smelt.sessions` bindings of the terminal UI: previews
//! of saved sessions, and a new session.

use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::index::LuaIndex;
use smelt_core::lua::module::LuaMod;

/// Options of `smelt.sessions.render_preview`.
#[derive(LuaOpts)]
#[lua(name = "smelt.sessions.PreviewOpts")]
struct PreviewOpts {
    /// The session is that of an agent that works for this one, as `smelt.agent.runs` lists it. Its transcript changes while the agent works.
    agent: Option<bool>,
    /// Window that shows the transcript. Its buffer receives the rows.
    win: super::win::LuaWin,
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

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("session")?, "smelt.session", Tier::UiHost);
    let saved = LuaMod::extend(lua, smelt.get("sessions")?, "smelt.sessions", Tier::UiHost);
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
            let agent = opts.agent == Some(true);
            // The one transcript of an agent changes in place.
            let mut cache_key = match opts.updated_at_ms.filter(|_| !agent) {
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
                        agent,
                        cache_key,
                        search,
                        width,
                        height,
                        window: opts.win.id,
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
    m.live_only_fn(
        "reset",
        "Start over: show a new session in this UI, with the mode, model and effort of this one. The one shown before ends, unless another UI shows it. Raises an error outside a UI.",
        &[],
        |_, ()| -> LuaResult<()> {
            crate::lua::with_app(|app| app.show_new_session())?.map_err(LuaError::RuntimeError)
        },
    )?;
    Ok(())
}
