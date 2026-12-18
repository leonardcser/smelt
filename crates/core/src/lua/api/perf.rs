//! `smelt.perf` - perf instrumentation for Lua: scope timers, the
//! collection toggle, and snapshots.

use crate::lua::doc::Tier;
use crate::lua::lua_type::LuaCallback;
use crate::lua::module::LuaMod;
use mlua::prelude::*;
use std::collections::HashSet;
use std::sync::Mutex;

// `smelt_perf::perf::begin` takes a `&'static str` so the sample map can
// key labels without copying. We accept labels that look like real
// identifiers (alphanumeric / `_` / `:` / `-`, ≤ 64 chars) and intern them
// - a real plugin's bounded set of buckets leaks at most once each. Anything
// else (random binary bytes, oversized labels) buckets into a single static
// fallback so callers can't make us malloc per call.
const FALLBACK: &str = "lua:user";
const MAX_LABEL_LEN: usize = 64;
const MAX_DISTINCT_LABELS: usize = 256;

fn label_is_clean(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_LABEL_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-' | b'.'))
}

fn intern_label(label: &str) -> &'static str {
    if !label_is_clean(label) {
        return FALLBACK;
    }
    static INTERNED: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let mut guard = INTERNED.lock().unwrap();
    let set = guard.get_or_insert_with(HashSet::new);
    if let Some(&existing) = set.get(label) {
        return existing;
    }
    if set.len() >= MAX_DISTINCT_LABELS {
        return FALLBACK;
    }
    let leaked: &'static str = Box::leak(label.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "perf",
        "Perf instrumentation: scope timers, the collection toggle, and snapshots of the samples. Collection is off by default; the inspector's timing tab (F12) turns it on while shown.",
        Tier::Host,
    )?;

    m.fn_(
        "time",
        "Run `fn()` and record its elapsed time under `label`. Returns whatever `fn` returns (single value). Cheap when perf collection is disabled.",
        &["label", "fn"],
        |_, (label, cb): (String, LuaCallback<(), mlua::Value>)| -> LuaResult<mlua::Value> {
            let label = intern_label(&label);
            let _perf = smelt_perf::perf::begin(label);
            cb.as_function().call::<mlua::Value>(())
        },
    )?;

    m.fn_(
        "enabled",
        "Return whether perf collection is enabled.",
        &[],
        |_, ()| -> LuaResult<bool> { Ok(smelt_perf::perf::enabled()) },
    )?;

    m.live_only_fn(
        "set_enabled",
        "Turn perf collection on or off.",
        &["on"],
        |_, on: bool| -> LuaResult<()> {
            smelt_perf::perf::set_enabled(on);
            Ok(())
        },
    )?;

    m.live_only_fn(
        "clear",
        "Clear all collected samples, durations and values.",
        &[],
        |_, ()| -> LuaResult<()> {
            smelt_perf::perf::clear();
            Ok(())
        },
    )?;

    m.fn_(
        "snapshot",
        "Return the collected samples as `{ durations, values, enabled }`. Duration rows have `label`, `count`, `last_us`, `p50_us`, `p95_us`, `p99_us`, `max_us` and `total_us`, sorted by `total_us`; value rows have `label`, `count`, `last`, `p50`, `p95`, `p99`, `max` and `total`. With `limit`, only the top `limit` duration rows and no value rows are built, which is cheap enough for panels that refresh often.",
        &["limit"],
        |lua, limit: Option<u64>| -> LuaResult<mlua::Table> {
            let snapshot = match limit {
                Some(limit) => smelt_perf::perf::snapshot_top(limit as usize),
                None => smelt_perf::perf::snapshot(),
            };
            snapshot_to_lua(lua, snapshot)
        },
    )?;

    Ok(())
}

fn snapshot_to_lua(lua: &Lua, snap: smelt_perf::perf::Snapshot) -> LuaResult<mlua::Table> {
    let out = lua.create_table()?;
    let durations = lua.create_table()?;
    for (i, row) in snap.durations.iter().enumerate() {
        let r = lua.create_table()?;
        r.set("label", row.label)?;
        r.set("count", row.count)?;
        r.set("last_us", row.last_us)?;
        r.set("p50_us", row.p50_us)?;
        r.set("p95_us", row.p95_us)?;
        r.set("p99_us", row.p99_us)?;
        r.set("max_us", row.max_us)?;
        r.set("total_us", row.total_us)?;
        durations.set(i + 1, r)?;
    }
    out.set("durations", durations)?;
    let values = lua.create_table()?;
    for (i, row) in snap.values.iter().enumerate() {
        let r = lua.create_table()?;
        r.set("label", row.label)?;
        r.set("count", row.count)?;
        r.set("last", row.last)?;
        r.set("p50", row.p50)?;
        r.set("p95", row.p95)?;
        r.set("p99", row.p99)?;
        r.set("max", row.max)?;
        r.set("total", row.total)?;
        values.set(i + 1, r)?;
    }
    out.set("values", values)?;
    out.set("enabled", smelt_perf::perf::enabled())?;
    Ok(out)
}
