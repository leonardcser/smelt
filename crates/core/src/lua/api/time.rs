//! `smelt.time` - clock reads, parsing and formatting, in Unix milliseconds.

use crate::lua::doc::Tier;
use crate::lua::module::LuaMod;
use crate::lua::LuaShared;
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Timelike, Utc};
use lua_doc_derive::LuaOpts;
use mlua::prelude::*;
use protocol::clock::WallZone;
use std::fmt::Write;
use std::sync::Arc;

/// Options accepted by `smelt.time.format` and `smelt.time.date`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.time.TimeOpts")]
pub struct LuaTimeOpts {
    /// Unix milliseconds to read. Defaults to now.
    pub at: Option<i64>,
    /// Read in UTC instead of the host's time zone.
    pub utc: Option<bool>,
}

/// Options accepted by `smelt.time.from_date`.
#[derive(Default, Debug, LuaOpts)]
#[lua(name = "smelt.time.FromDateOpts")]
pub struct LuaFromDateOpts {
    /// Read the fields in UTC instead of the host's time zone.
    pub utc: Option<bool>,
}

/// Calendar fields of a time, as `smelt.time.date` returns them.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.time.Date")]
pub struct LuaDate {
    /// Full year, such as 2025.
    pub year: i64,
    /// 1 to 12.
    pub month: i64,
    /// Day of the month, 1 to 31.
    pub day: i64,
    /// 0 to 23.
    pub hour: i64,
    /// 0 to 59.
    pub min: i64,
    /// 0 to 59.
    pub sec: i64,
    /// Day of the week, 1 for Sunday to 7 for Saturday.
    pub wday: i64,
    /// Day of the year, 1 for January 1.
    pub yday: i64,
}

impl mlua::IntoLua for LuaDate {
    fn into_lua(self, lua: &Lua) -> LuaResult<mlua::Value> {
        let table = lua.create_table()?;
        table.set("year", self.year)?;
        table.set("month", self.month)?;
        table.set("day", self.day)?;
        table.set("hour", self.hour)?;
        table.set("min", self.min)?;
        table.set("sec", self.sec)?;
        table.set("wday", self.wday)?;
        table.set("yday", self.yday)?;
        Ok(mlua::Value::Table(table))
    }
}

/// Calendar fields `smelt.time.from_date` reads. Out-of-range fields carry
/// over, so `day = 32` is the first of the next month.
#[derive(Debug, LuaOpts)]
#[lua(name = "smelt.time.DateFields")]
pub struct LuaDateFields {
    /// Full year, such as 2025.
    pub year: i64,
    /// January is 1.
    pub month: i64,
    /// Day of the month, from 1.
    pub day: i64,
    /// Defaults to 0.
    pub hour: Option<i64>,
    /// Defaults to 0.
    pub min: Option<i64>,
    /// Defaults to 0.
    pub sec: Option<i64>,
}

/// The zone a read uses: UTC when asked, else the host clock's.
fn zone(shared: &LuaShared, utc: Option<bool>) -> WallZone {
    if utc == Some(true) {
        return WallZone::Utc;
    }
    shared.clock().zone()
}

fn now_ms(shared: &LuaShared) -> i64 {
    protocol::clock::unix_time_ms(shared.clock().as_ref()) as i64
}

/// The time `opts` names, or `None` when it is out of range.
fn time_at(shared: &LuaShared, opts: &LuaTimeOpts) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(opts.at.unwrap_or_else(|| now_ms(shared)))
        .single()
}

fn date<Tz: TimeZone>(at: DateTime<Tz>) -> LuaDate {
    LuaDate {
        year: i64::from(at.year()),
        month: i64::from(at.month()),
        day: i64::from(at.day()),
        hour: i64::from(at.hour()),
        min: i64::from(at.minute()),
        sec: i64::from(at.second()),
        wday: i64::from(at.weekday().number_from_sunday()),
        yday: i64::from(at.ordinal()),
    }
}

/// Unix milliseconds of `fields` in `zone`, carrying out-of-range fields
/// over. `None` when the result is out of range or does not exist, such as
/// a local time skipped by a daylight saving change.
fn from_date(fields: &LuaDateFields, zone: WallZone) -> Option<i64> {
    let months = fields.year.checked_mul(12)?.checked_add(fields.month - 1)?;
    let year = i32::try_from(months.div_euclid(12)).ok()?;
    let month = u32::try_from(months.rem_euclid(12) + 1).ok()?;
    let seconds = (fields.day - 1)
        .checked_mul(86_400)?
        .checked_add(fields.hour.unwrap_or(0).checked_mul(3_600)?)?
        .checked_add(fields.min.unwrap_or(0).checked_mul(60)?)?
        .checked_add(fields.sec.unwrap_or(0))?;
    let naive = NaiveDate::from_ymd_opt(year, month, 1)?
        .and_hms_opt(0, 0, 0)?
        .checked_add_signed(chrono::TimeDelta::try_seconds(seconds)?)?;
    let at = match zone {
        WallZone::Utc => naive.and_utc().timestamp_millis(),
        WallZone::Local => Local
            .from_local_datetime(&naive)
            .earliest()?
            .timestamp_millis(),
    };
    Some(at)
}

pub(super) fn register(lua: &Lua, smelt: &mlua::Table, shared: &Arc<LuaShared>) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "time",
        "Clock reads, parsing and formatting. Timestamps are Unix milliseconds everywhere. The wall clock and its time zone come from the host, so tests can freeze both.",
        Tier::Host,
    )?;
    m.fn_(
        "now_ms",
        "Return the current Unix timestamp in milliseconds: wall time, which can jump when the system clock is set. Animate with `monotonic_ms()` instead.",
        &[],
        {
            let shared = Arc::clone(shared);
            move |_, ()| Ok(now_ms(&shared))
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
        "Format a time with a strftime-style format string: now, or Unix milliseconds `opts.at`, in the host's time zone or in UTC with `opts.utc`. Returns nil for a time out of range and raises on an invalid format.",
        &["format", "opts"],
        {
            let shared = Arc::clone(shared);
            move |_, (format, opts): (String, Option<LuaTimeOpts>)| {
            let opts = opts.unwrap_or_default();
            let Some(at) = time_at(&shared, &opts) else {
                return Ok(None);
            };
            let mut out = String::new();
            let written = match zone(&shared, opts.utc) {
                WallZone::Utc => write!(out, "{}", at.format(&format)),
                WallZone::Local => write!(out, "{}", at.with_timezone(&Local).format(&format)),
            };
            written.map_err(|_| {
                LuaError::RuntimeError(format!("smelt.time.format: invalid format `{format}`"))
            })?;
            Ok(Some(out))
            }
        },
    )?;
    m.fn_(
        "date",
        "Return the calendar fields of a time: now, or Unix milliseconds `opts.at`, in the host's time zone or in UTC with `opts.utc`. Returns nil for a time out of range. See `smelt.time.Date`.",
        &["opts"],
        {
            let shared = Arc::clone(shared);
            move |_, opts: Option<LuaTimeOpts>| {
                let opts = opts.unwrap_or_default();
                Ok(time_at(&shared, &opts).map(|at| match zone(&shared, opts.utc) {
                    WallZone::Utc => date(at),
                    WallZone::Local => date(at.with_timezone(&Local)),
                }))
            }
        },
    )?;
    m.fn_(
        "from_date",
        "Return the Unix milliseconds of calendar `fields`, read in the host's time zone or in UTC with `opts.utc`. Fields out of range carry over, so `{ year = 2026, month = 12, day = 32 }` is January 1 of 2027. Returns nil when the time is out of range or does not exist, such as a local time a daylight saving change skips.",
        &["fields", "opts"],
        {
            let shared = Arc::clone(shared);
            move |_, (fields, opts): (LuaDateFields, Option<LuaFromDateOpts>)| {
                let utc = opts.and_then(|opts| opts.utc);
                Ok(from_date(&fields, zone(&shared, utc)))
            }
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(year: i64, month: i64, day: i64, hour: i64) -> LuaDateFields {
        LuaDateFields {
            year,
            month,
            day,
            hour: Some(hour),
            min: None,
            sec: None,
        }
    }

    #[test]
    fn from_date_carries_out_of_range_fields_over() {
        let new_year = from_date(&fields(2027, 1, 1, 0), WallZone::Utc).unwrap();
        assert_eq!(
            from_date(&fields(2026, 12, 32, 0), WallZone::Utc),
            Some(new_year)
        );
        assert_eq!(
            from_date(&fields(2026, 13, 1, 0), WallZone::Utc),
            Some(new_year)
        );
        assert_eq!(
            from_date(&fields(2026, 12, 31, 24), WallZone::Utc),
            Some(new_year)
        );
        assert_eq!(new_year, 1_798_761_600_000);
    }

    #[test]
    fn date_reads_calendar_fields_with_sunday_first() {
        let at = Utc.timestamp_millis_opt(1_798_761_600_000).unwrap();
        let fields = date(at);
        assert_eq!((fields.year, fields.month, fields.day), (2027, 1, 1));
        assert_eq!((fields.wday, fields.yday), (6, 1));
    }
}
