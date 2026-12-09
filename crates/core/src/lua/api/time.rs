//! `smelt.time` - clock reads, parsing and formatting, in Unix milliseconds.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use chrono::{Local, TimeZone, Utc};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use std::fmt::Write;

/// Options accepted by `smelt.time.format`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.time.FormatOpts")]
pub struct LuaFormatOpts {
    /// Format in UTC instead of the local time zone.
    pub utc: Option<bool>,
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table) -> LuaResult<()> {
    let m = LuaMod::supported(
        lua,
        smelt,
        "time",
        "Clock reads, parsing and formatting. Timestamps are Unix milliseconds everywhere. The wall clock comes from the host, so tests can freeze it.",
        Tier::Host,
    )?;
    m.fn_(
        "now_ms",
        "Return the current Unix timestamp in milliseconds: wall time, which can jump when the system clock is set. Animate with `monotonic_ms()` instead.",
        &[],
        |_, ()| {
            let ms = crate::host::try_with_core(|core| {
                engine::clock::unix_time_ms(core.clock.as_ref())
            })
            .unwrap_or(0);
            Ok(ms)
        },
    )?;
    m.fn_(
        "monotonic_ms",
        "Return milliseconds since smelt started, on a monotonic clock that never jumps. Use it for deadlines and animation, never as a timestamp. Paint callbacks see the same clock as `ctx.now_ms`.",
        &[],
        |_, ()| Ok(crate::host::try_with_core(|core| core.monotonic_ms()).unwrap_or(0)),
    )?;
    m.fn_(
        "parse_iso8601",
        "Parse an ISO-8601 / RFC3339 timestamp and return Unix milliseconds, or nil when the input is invalid.",
        &["timestamp"],
        |_, timestamp: String| {
            Ok(chrono::DateTime::parse_from_rfc3339(&timestamp)
                .ok()
                .map(|dt| dt.timestamp_millis()))
        },
    )?;
    m.fn_(
        "format",
        "Format Unix milliseconds with a strftime-style format string, in the local time zone or in UTC with `{ utc = true }`. Returns nil for a timestamp out of range and raises on an invalid format.",
        &["timestamp_ms", "format", "opts"],
        |_, (timestamp_ms, format, opts): (i64, String, Option<LuaFormatOpts>)| {
            let utc = opts.and_then(|opts| opts.utc).unwrap_or(false);
            let Some(at) = Utc.timestamp_millis_opt(timestamp_ms).single() else {
                return Ok(None);
            };
            let mut out = String::new();
            let written = if utc {
                write!(out, "{}", at.format(&format))
            } else {
                write!(out, "{}", at.with_timezone(&Local).format(&format))
            };
            written.map_err(|_| {
                LuaError::RuntimeError(format!("smelt.time.format: invalid format `{format}`"))
            })?;
            Ok(Some(out))
        },
    )?;
    Ok(())
}
