//! `smelt.history` bindings - past submitted prompts.

use lua_doc_derive::{LuaAlias, LuaOpts};
use mlua::prelude::*;
use smelt_core::lua::doc::Tier;
use smelt_core::lua::module::LuaMod;

#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.history.MatchOpts")]
struct MatchOpts {
    /// Maximum number of results. Defaults to 50.
    limit: Option<usize>,
}

/// Strongest matching tier. An empty query returns `recent`.
#[derive(Debug, LuaAlias)]
#[lua(
    name = "smelt.history.MatchKind",
    mirror = "smelt_core::fuzzy::history::Tier"
)]
enum MatchKind {
    Recent,
    Exact,
    Prefix,
    WordStart,
    Substring,
    Fuzzy,
}

/// One distinct prompt in ranked history results.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.history.Match")]
struct HistoryMatch {
    /// Original text of the latest occurrence, including whitespace.
    text: LuaString,
    /// Latest 1-based position in `entries()` (larger is newer).
    index: usize,
    /// Stored occurrences after trimming surrounding whitespace. Consecutive duplicates are suppressed when recording.
    frequency: usize,
    /// How the query matched this prompt.
    #[lua(rename = "match")]
    kind: MatchKind,
}

impl IntoLua for HistoryMatch {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let row = lua.create_table_with_capacity(0, 4)?;
        row.raw_set("text", self.text)?;
        row.raw_set("index", self.index)?;
        row.raw_set("frequency", self.frequency)?;
        row.raw_set("match", self.kind)?;
        Ok(LuaValue::Table(row))
    }
}

pub(super) fn register(
    lua: &Lua,
    smelt: &mlua::Table,
    shared: &std::sync::Arc<crate::lua::LuaShared>,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "history",
        "Prompt history entries and search. UiHost-only.",
        Tier::UiHost,
    )?;
    m.declaration_fn(
        "entries",
        "Return the prompt history as an array of strings, oldest first. Mirrors what the up-arrow recall in the input bar walks through.",
        &[],
        |lua, ()| -> LuaResult<mlua::Table> {
            crate::lua::try_with_conversation_host(|host| lua.create_sequence_from(host.prompt_history().entries()))
                .unwrap_or_else(|| lua.create_table())
        },
    )?;
    m.private_declaration_fn("count", &[], |_, ()| {
        Ok(
            crate::lua::try_with_conversation_host(|host| host.prompt_history().entries().len())
                .unwrap_or_default(),
        )
    })?;
    m.declaration_fn(
        "entry",
        "Return one original prompt by its 1-based history index, or nil if out of range.",
        &["index"],
        |lua, index: usize| {
            crate::lua::try_with_conversation_host(|host| {
                host.prompt_history()
                    .entries()
                    .nth(index.checked_sub(1)?)
                    .map(|entry| lua.create_string(entry))
            })
            .flatten()
            .transpose()
        },
    )?;
    let sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_continuations",
        &["task_id", "prefix", "limit", "max_bytes"],
        move |_, (task_id, prefix, limit, max_bytes): (u64, String, Option<usize>, Option<usize>)| {
            let lookup = crate::lua::with_conversation_host(|host| {
                host.prompt_history().continuations(
                    prefix,
                    limit.unwrap_or(50),
                    max_bytes.unwrap_or(usize::MAX),
                )
            })?;
            sink.clone().spawn_blocking_with(task_id, move || {
                let rows = lookup();
                move |lua: &Lua| rows.into_lua(lua)
            });
            Ok(())
        },
    )?;
    let sink = shared.core.resume_sink();
    m.private_live_only_fn(
        "__start_complete",
        &["task_id", "text"],
        move |_, (task_id, text): (u64, String)| {
            let predict =
                crate::lua::with_conversation_host(|host| host.prompt_history().complete(text))?;
            sink.clone().spawn_blocking_with(task_id, move || {
                let hit = predict();
                move |lua: &Lua| super::text::prediction(lua, hit)
            });
            Ok(())
        },
    )?;
    m.declaration_fn(
        "search",
        "Return up to `limit` (default: all) 1-based history indices, best first. Literal matches require every query word in any order. Exact prompts and complete prefixes rank first. A visible whole word beats an incomplete prefix. Word starts rank above substrings, then short forms of a single word on the first line (`cmit` for `commit`). Prefer visible phrases and complete words before recency. Uppercase letters make the query case-sensitive. An empty query lists the newest distinct prompts.",
        &["query", "limit"],
        |_, (query, limit): (String, Option<usize>)| -> LuaResult<Vec<usize>> {
            let limit = limit.unwrap_or(usize::MAX);
            Ok(crate::lua::try_with_conversation_host(|host| {
                host.prompt_history().search_index().matches(&query, limit).map(|hit| hit.index + 1).collect()
            }).unwrap_or_default())
        },
    )?;
    m.declaration_fn(
        "matches",
        "Return distinct prompts in `search()` order, including original text, latest index, stored frequency and match kind. Returns up to 50 by default. Use `smelt.history.matches(\"run the\", { limit = 10 })` to transfer only the top ten results. Frequency does not affect ranking.",
        &["query", "opts"],
        |lua, (query, opts): (String, Option<MatchOpts>)| -> LuaResult<Vec<HistoryMatch>> {
            let limit = opts.and_then(|opts| opts.limit).unwrap_or(50);
            crate::lua::try_with_conversation_host(|host| {
                host.prompt_history().search_index().matches(&query, limit).map(|hit| Ok(HistoryMatch {
                    text: lua.create_string(hit.text)?,
                    index: hit.index + 1,
                    frequency: hit.frequency,
                    kind: hit.tier.into(),
                })).collect()
            }).unwrap_or_else(|| Ok(Vec::new()))
        },
    )?;
    Ok(())
}
