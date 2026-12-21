//! `smelt.fuzzy` - score / rank candidates with the fuzzy matcher.

use crate::fuzzy::{label, respects_case, CaseMatching};
use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use mlua::prelude::*;

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "fuzzy",
        "Fuzzy-match ranking: Smith-Waterman alignment that favors path and word boundaries.",
        Tier::Host,
    )?;
    m.fn_(
        "rank",
        "Rank `items` by fuzzy match against `query`. Returns 1-based indices, best first. Empty query → identity order. Items may be strings or tables with `label`/`description`/`search_terms`; set `_hay` to a precomputed concatenated haystack to skip per-call concatenation. `opts.casing` is `\"smart\"` (default: case-insensitive until `query` contains an uppercase letter), `\"ignore\"` or `\"respect\"`.",
        &["items", "query", "opts"],
        |_, (items, query, opts): (mlua::Table, String, Option<mlua::Table>)| -> LuaResult<Vec<usize>> {
            let casing = casing(opts.as_ref())?;
            let len = items.raw_len();
            if query.is_empty() {
                return Ok((1..=len).collect());
            }
            let mut haystacks: Vec<String> = Vec::with_capacity(len);
            let mut original_idx: Vec<usize> = Vec::with_capacity(len);
            for i in 1..=len {
                let val: mlua::Value = items.raw_get(i)?;
                let hay = match val {
                    mlua::Value::String(s) => s.to_str()?.to_owned(),
                    mlua::Value::Table(t) => {
                        if let Ok(h) = t.get::<String>("_hay") {
                            h
                        } else {
                            let label: String = t.get("label").unwrap_or_default();
                            let desc: String = t.get("description").unwrap_or_default();
                            let terms: String = t.get("search_terms").unwrap_or_default();
                            let mut s = String::with_capacity(
                                label.len() + desc.len() + terms.len() + 2,
                            );
                            s.push_str(&label);
                            s.push(' ');
                            s.push_str(&desc);
                            s.push(' ');
                            s.push_str(&terms);
                            s
                        }
                    }
                    _ => continue,
                };
                haystacks.push(hay);
                original_idx.push(i);
            }
            Ok(crate::fuzzy::fuzzy_rank(&query, &haystacks, casing)
                .into_iter()
                .map(|i| original_idx[i])
                .collect())
        },
    )?;

    m.private_fn("labels", &["query"], |lua, query: String| {
        let Some(query) = label::Query::new(&query) else {
            return Ok(None);
        };
        let query = std::sync::Arc::new(query);
        let labels = lua.create_table()?;
        labels.set("exact", label::Rank::Exact as u8)?;
        let rank = lua.create_function({
            let query = query.clone();
            move |_, (text, name): (LuaString, bool)| {
                Ok(query
                    .rank(&text.to_str()?, name)
                    .map_or(0, |rank| rank as u8))
            }
        })?;
        labels.set("rank", rank)?;
        labels.set(
            "literal",
            lua.create_function({
                let query = query.clone();
                move |_, text: LuaString| Ok(query.literal_rank(&text.to_str()?).is_some())
            })?,
        )?;
        for (field, name) in [("label", false), ("name", true)] {
            let query = query.clone();
            labels.set(
                field,
                lua.create_function(move |_, text: LuaString| {
                    Ok(ranges(query.highlights(&text.to_str()?, name)))
                })?,
            )?;
        }
        Ok(Some(labels))
    })?;
    m.private_fn(
        "words",
        &["query", "path"],
        |lua, (query, path): (String, bool)| {
            let query = query.trim().to_owned();
            let Ok(pattern) = smelt_transcript::code_search::Pattern::words(&query) else {
                return Ok(None);
            };
            let sensitive = respects_case(CaseMatching::Smart, &query);
            let mut matcher = path.then(|| crate::fuzzy::Matcher::new(&query, CaseMatching::Smart));
            lua.create_function_mut(move |_, (line, literal_only): (LuaString, Option<bool>)| {
                let line = line.to_str()?;
                let mut hits = pattern.find_graphemes(&line);
                if hits.is_empty() && !literal_only.unwrap_or(false) {
                    hits.extend(match &mut matcher {
                        Some(matcher) => label::path_component(&line, matcher),
                        None => label::abbreviation(&line, &query, sensitive),
                    });
                }
                Ok(ranges(hits))
            })
            .map(Some)
        },
    )?;
    Ok(())
}

fn ranges(hits: Vec<std::ops::Range<usize>>) -> Vec<[usize; 2]> {
    hits.into_iter().map(|hit| [hit.start, hit.end]).collect()
}

fn casing(opts: Option<&mlua::Table>) -> LuaResult<CaseMatching> {
    let Some(name) = opts
        .map(|t| t.get::<Option<String>>("casing"))
        .transpose()?
        .flatten()
    else {
        return Ok(CaseMatching::Smart);
    };
    match name.as_str() {
        "smart" => Ok(CaseMatching::Smart),
        "ignore" => Ok(CaseMatching::Ignore),
        "respect" => Ok(CaseMatching::Respect),
        other => Err(LuaError::runtime(format!(
            "smelt.fuzzy: invalid casing {other:?}, expected \"smart\", \"ignore\" or \"respect\""
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(lua: &Lua, casing: &str) -> mlua::Table {
        let table = lua.create_table().unwrap();
        table.set("casing", casing).unwrap();
        table
    }

    #[test]
    fn casing_defaults_to_smart() {
        let lua = Lua::new();
        assert_eq!(casing(None).unwrap(), CaseMatching::Smart);
        assert_eq!(
            casing(Some(&lua.create_table().unwrap())).unwrap(),
            CaseMatching::Smart
        );
    }

    #[test]
    fn casing_parses_every_mode() {
        let lua = Lua::new();
        assert_eq!(
            casing(Some(&opts(&lua, "smart"))).unwrap(),
            CaseMatching::Smart
        );
        assert_eq!(
            casing(Some(&opts(&lua, "ignore"))).unwrap(),
            CaseMatching::Ignore
        );
        assert_eq!(
            casing(Some(&opts(&lua, "respect"))).unwrap(),
            CaseMatching::Respect
        );
    }

    #[test]
    fn casing_rejects_unknown_modes() {
        let lua = Lua::new();
        let err = casing(Some(&opts(&lua, "loud"))).unwrap_err().to_string();
        assert!(err.contains("invalid casing \"loud\""), "{err}");
    }
}
