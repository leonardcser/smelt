//! `smelt.transcript.references`.
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::api::references::{row, Kind};
use smelt_core::lua::lua_type::LuaType;
use smelt_core::lua::{doc::Tier, module::LuaMod};
use smelt_transcript::content::references::recent::{Cache, Hit, Query, Window};
use std::sync::{Arc, Mutex};

#[derive(Debug, LuaAlias)]
#[lua(
    name = "smelt.transcript.ReferenceSource",
    mirror = "smelt_transcript::content::references::recent::Source"
)]
enum Source {
    Assistant,
    User,
    Exec,
    Delivery,
    #[lua(rename = "tool_summary")]
    ToolSummary,
    #[lua(rename = "tool_argument")]
    ToolArgument,
    #[lua(rename = "tool_output")]
    ToolOutput,
}

#[derive(Debug, Default, LuaOpts)]
#[lua(name = "smelt.transcript.ReferenceOpts")]
struct Options {
    /// Fields to read. Defaults to assistant text only.
    sources: Option<Vec<Source>>,
    /// Only return these reference kinds. Defaults to all.
    kinds: Option<Vec<Kind>>,
    /// Maximum number of results, default 256, at most 1024.
    limit: Option<usize>,
    /// Maximum recent messages or blocks per source.
    per_source: Option<usize>,
}

impl From<Options> for Query {
    fn from(o: Options) -> Self {
        Query {
            sources: o.sources.map(|v| v.into_iter().map(Into::into).collect()),
            kinds: o.kinds.map(|v| v.into_iter().map(Into::into).collect()),
            limit: o.limit,
            per_source: o.per_source,
        }
    }
}

/// Transcript references as Lua rows.
struct Rows(Vec<Hit>);

impl IntoLua for Rows {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let rows = lua.create_table_with_capacity(self.0.len(), 0)?;
        for hit in self.0 {
            let t = row(lua, hit.reference)?;
            t.raw_set("source", Source::from(hit.source))?;
            t.raw_set("tool", hit.tool)?;
            rows.raw_push(t)?;
        }
        Ok(LuaValue::Table(rows))
    }
}

pub(super) fn register(
    lua: &Lua,
    smelt: &LuaTable,
    shared: &Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::extend(
        lua,
        smelt.get("transcript")?,
        "smelt.transcript",
        Tier::UiHost,
    );
    let _ = Options::lua_type();
    let shared = Arc::clone(&shared.core);
    let cache = Arc::new(Mutex::new(Cache::default()));
    m.private_live_only_fn(
        "__references",
        &["opts"],
        move |_, opts: Option<Options>| {
            let query = opts.unwrap_or_default().into();
            let previous = std::mem::take(&mut *cache.lock().unwrap());
            let window = crate::lua::with_app(|app| {
                let session = app.session_id();
                Window::capture(app.transcript.history(), session, query, previous)
            })?;
            let cache = cache.clone();
            Ok(shared.start_blocking(move || {
                let (hits, updated) = window.lookup();
                *cache.lock().unwrap() = updated;
                Ok(Rows(hits))
            }))
        },
    )
}
