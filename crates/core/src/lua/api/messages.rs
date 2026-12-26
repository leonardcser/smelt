//! `smelt.messages` - persistent message log. Full bodies (with tracebacks) live here; toasts show only the first line.

use crate::lua::doc::Tier;
use crate::lua::lua_type::LuaType;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use crate::messages::MessageKind;
use mlua::prelude::*;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// A message kind named in Lua: `"info"`, `"success"`, `"warn"` or `"error"`.
struct LuaMessageKind(MessageKind);

impl LuaType for LuaMessageKind {
    fn lua_type() -> String {
        r#""info"|"success"|"warn"|"error""#.into()
    }
}

impl FromLua for LuaMessageKind {
    fn from_lua(value: mlua::Value, lua: &Lua) -> LuaResult<Self> {
        let kind = String::from_lua(value, lua)?;
        MessageKind::parse(&kind).map(Self).ok_or_else(|| {
            LuaError::RuntimeError(format!(
                "smelt.messages.append: kind must be \"info\", \"success\", \"warn\" or \"error\", got \"{kind}\""
            ))
        })
    }
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "messages",
        "Persistent message log with full bodies and tracebacks.",
        Tier::Host,
    )?;
    let s = shared.clone();
    m.fn_(
        "list",
        "Return every persisted message as rows of `{ kind, source, summary, full, ts_ms, count }`, ordered oldest-first. `count` is how many times the message arrived in a row; repeats of the newest message fold into it and `ts_ms` is the last arrival.",
        &[],
        move |lua, ()| -> LuaResult<mlua::Table> {
            let messages = s
                .services.messages
                .lock()
                .map_err(|e| LuaError::RuntimeError(format!("messages lock: {e}")))?;
            let out = lua.create_table()?;
            for (i, entry) in messages.entries().iter().enumerate() {
                let row = lua.create_table()?;
                row.set("kind", entry.kind.as_str())?;
                row.set("source", entry.source.clone())?;
                row.set("summary", entry.summary.clone())?;
                row.set("full", entry.full.clone())?;
                row.set("ts_ms", system_time_to_ms(entry.ts))?;
                row.set("count", entry.count)?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        },
    )?;

    let s = shared.clone();
    m.live_only_fn(
        "clear",
        "Drop every message from the log.",
        &[],
        move |_, ()| -> LuaResult<()> {
            if let Ok(mut m) = s.services.messages.lock() {
                m.clear();
            }
            Ok(())
        },
    )?;

    let s = shared.clone();
    m.live_only_fn(
        "append",
        "Append a message of `kind` attributed to `source` with body `msg`. Raises on any other kind.",
        &["kind", "source", "msg"],
        move |_, (kind, source, msg): (LuaMessageKind, String, String)| -> LuaResult<()> {
            if let Ok(mut m) = s.services.messages.lock() {
                m.append(kind.0, source, msg);
            }
            Ok(())
        },
    )?;

    Ok(())
}

fn system_time_to_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
