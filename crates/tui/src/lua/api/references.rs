//! Reference rows have the same shape for arbitrary text and transcript sources.
use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::lua_type::LuaType;
use smelt_core::lua::{doc::Tier, module::LuaMod};
use smelt_transcript::content::references::{
    extract,
    recent::{Cache, Query},
    Format, Reference, Target,
};
use std::sync::{Arc, Mutex};

#[derive(Debug, LuaAlias)]
#[lua(
    name = "smelt.text.ReferenceKind",
    mirror = "smelt_transcript::content::references::Kind"
)]
enum Kind {
    Path,
    Name,
    Url,
    Email,
    Code,
}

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

fn row(lua: &Lua, r: Reference) -> LuaResult<LuaTable> {
    let t = lua.create_table_with_capacity(0, 9)?;
    t.raw_set("text", r.text)?;
    t.raw_set("kind", Kind::from(r.target.kind()))?;
    t.raw_set("start_byte", r.range.start)?;
    t.raw_set("end_byte", r.range.end)?;
    t.raw_set("inline_code", r.inline_code)?;
    match r.target {
        Target::Path { path, line, column } => {
            t.raw_set("path", path)?;
            t.raw_set("line", line)?;
            t.raw_set("column", column)?;
        }
        Target::Url {
            host,
            has_query,
            has_fragment,
        } => {
            t.raw_set("host", host)?;
            t.raw_set("has_query", has_query)?;
            t.raw_set("has_fragment", has_fragment)?;
        }
        _ => {}
    }
    Ok(t)
}

pub(super) fn register_text(lua: &Lua, smelt: &LuaTable) -> LuaResult<()> {
    let m = LuaMod::extend(lua, smelt.get("text")?, "smelt.text", Tier::Host);
    m.private_fn(
        "__references",
        &["text", "format", "limit"],
        |lua, (text, format, limit): (String, Option<String>, Option<usize>)| {
            let format = match format.as_deref() {
                None | Some("plain") => Format::Plain,
                Some("markdown") => Format::Markdown,
                _ => return Err(LuaError::runtime("expected 'plain' or 'markdown'")),
            };
            extract(&text, format, limit.unwrap_or(256))
                .into_iter()
                .map(|r| row(lua, r))
                .collect::<LuaResult<Vec<_>>>()
        },
    )
}

pub(super) fn register_transcript(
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
    let sink = shared.core.resume_sink();
    let cache = Arc::new(Mutex::new(Cache::default()));
    m.private_live_only_fn(
        "__start_references",
        &["id", "opts"],
        move |_, (id, opts): (u64, Option<Options>)| {
            let query = opts.unwrap_or_default().into();
            let previous = std::mem::take(&mut *cache.lock().unwrap());
            let (mut window, store) = crate::lua::with_conversation_host(|host| {
                host.transcript_reference_window(query, previous)
            })?;
            let cache = cache.clone();
            sink.clone().spawn_blocking_with(id, move || {
                let read = if window.needs_storage() {
                    store.map_or(Ok(()), |addr| {
                        addr.reader()
                            .map_err(|e| e.to_string())
                            .and_then(|reader| window.fill(&reader))
                    })
                } else {
                    Ok(())
                };
                let result = read.map(|_| {
                    let (hits, updated) = window.lookup();
                    *cache.lock().unwrap() = updated;
                    hits
                });
                move |lua: &Lua| -> LuaResult<LuaValue> {
                    let hits = match result {
                        Ok(hits) => hits,
                        Err(err) => return err.into_lua(lua),
                    };
                    let rows = lua.create_table_with_capacity(hits.len(), 0)?;
                    for hit in hits {
                        let t = row(lua, hit.reference)?;
                        t.raw_set("source", Source::from(hit.source))?;
                        t.raw_set("tool", hit.tool)?;
                        rows.raw_push(t)?;
                    }
                    Ok(LuaValue::Table(rows))
                }
            });
            Ok(())
        },
    )
}
