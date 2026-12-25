use crate::db::signed;
use crate::error::Result;
use crate::Store;
use protocol::UsageTotal;

pub(crate) const DAY_MS: u64 = 86_400_000;
/// Calls before yesterday that trigger folding them into daily rows.
const FOLD_ROWS: i64 = 1_000;

const PUBLIC_COLUMNS: &[&str] = &[
    "timestamp_ms",
    "calls",
    "model",
    "prompt_tokens",
    "completion_tokens",
    "cost_usd",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "provider",
    "session_id",
    "background",
];

/// Which calls to add up, and what to tell apart.
#[derive(Clone, Debug, Default)]
pub struct UsageQuery {
    pub since_ms: Option<u64>,
    /// Only the calls before this.
    pub until_ms: Option<u64>,
    /// Tell apart stretches of this length, counted from the Unix epoch.
    pub every_ms: Option<u64>,
    pub provider: bool,
    pub model: bool,
    /// The directory the session works in.
    pub cwd: bool,
    pub session: bool,
}

/// The calls that share everything a [`UsageQuery`] tells apart. What it does
/// not is `None`, like what is unknown.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageGroup {
    pub start_ms: Option<u64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub session: Option<String>,
    pub total: UsageTotal,
}

impl Store {
    /// The usage of every session, oldest first. Calls before yesterday may
    /// count as made at the start of their UTC day.
    pub fn usage(&self, query: &UsageQuery) -> Result<Vec<UsageGroup>> {
        let told_apart = |wanted, column: &'static str| if wanted { column } else { "NULL" };
        // Dividing by NULL is NULL too.
        let sql = format!(
            "SELECT timestamp_ms / ?1 * ?1, {}, {}, {}, {}, SUM(calls), SUM(prompt_tokens),
                 SUM(completion_tokens), SUM(cache_read_tokens), SUM(cache_write_tokens),
                 SUM(reasoning_tokens), SUM(usage.cost_usd)
             FROM usage LEFT JOIN sessions ON sessions.id = session_id
             WHERE timestamp_ms >= ?2 AND timestamp_ms < ?3
             GROUP BY 1, 2, 3, 4, 5 ORDER BY 1",
            told_apart(query.provider, "provider"),
            told_apart(query.model, "usage.model"),
            told_apart(query.cwd, "cwd"),
            told_apart(query.session, "session_id"),
        );
        let conn = self.connect()?;
        let mut rows = conn.prepare(&sql)?;
        let range = rusqlite::params![
            query.every_ms.map(signed),
            signed(query.since_ms.unwrap_or(0)),
            signed(query.until_ms.unwrap_or(u64::MAX)),
        ];
        let rows = rows.query_map(range, |row| {
            let count = |column| {
                let count: rusqlite::Result<Option<i64>> = row.get(column);
                count.map(|count| count.unwrap_or(0).max(0) as u64)
            };
            let start: Option<i64> = row.get(0)?;
            Ok(UsageGroup {
                start_ms: start.map(|start| start.max(0) as u64),
                provider: row.get(1)?,
                model: row.get(2)?,
                cwd: row.get(3)?,
                session: row.get(4)?,
                total: UsageTotal {
                    calls: count(5)?,
                    prompt_tokens: count(6)?,
                    completion_tokens: count(7)?,
                    cache_read_tokens: count(8)?,
                    cache_write_tokens: count(9)?,
                    reasoning_tokens: count(10)?,
                    cost_usd: row.get(11)?,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A read-only SQL connection exposing only the public usage projection.
    pub fn public_reader(&self) -> Result<rusqlite::Connection> {
        use rusqlite::hooks::{AuthAction::*, AuthContext, Authorization};
        // The first operation on a fresh or older store may itself be a read.
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let open = || -> Result<_> {
            let path = self.resolved_database_path()?;
            Ok(rusqlite::Connection::open_with_flags(path, flags)?)
        };
        let mut db = match open() {
            Ok(db) if crate::db::is_current(&db)? => db,
            _ => {
                drop(self.connect()?);
                open()?
            }
        };
        db.execute_batch(&format!(
            "PRAGMA trusted_schema=OFF;
             CREATE TEMP VIEW usage AS SELECT {} FROM main.usage;
             PRAGMA query_only=ON",
            PUBLIC_COLUMNS.join(", "),
        ))?;
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            Select | Recursive | Function { .. } => Authorization::Allow,
            Read {
                table_name: "usage",
                column_name,
            } if ctx.database_name == Some("temp")
                || (ctx.accessor == Some("usage") && PUBLIC_COLUMNS.contains(&column_name)) =>
            {
                Authorization::Allow
            }
            _ => Authorization::Deny,
        }))?;
        Ok(db)
    }

    /// Persist a paid call independently of session saves and ledger maintenance.
    pub fn record_usage(
        &self,
        session_id: &str,
        call: &protocol::RequestUsage,
        at_ms: u64,
    ) -> Result<()> {
        let usage = &call.usage;
        self.connect_ledger()?.execute(
            "INSERT INTO usage (timestamp_ms, calls, model, prompt_tokens, completion_tokens,
                 cost_usd, cache_read_tokens, cache_write_tokens, reasoning_tokens,
                 provider, session_id, background)
             VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULLIF(?9, ''), ?10, ?11)",
            rusqlite::params![
                signed(at_ms),
                call.model,
                usage.prompt_tokens.unwrap_or(0),
                usage.completion_tokens.unwrap_or(0),
                call.cost_usd,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.reasoning_tokens,
                call.provider,
                session_id,
                call.background,
            ],
        )?;
        Ok(())
    }
}

/// Keep today and yesterday at call resolution. Probe the partial index before
/// taking a write lock. Another writer may have folded the rows in between.
pub(crate) fn fold_pending(conn: &mut rusqlite::Connection, day: u64) -> Result<()> {
    let cutoff = signed(day.saturating_sub(1) * DAY_MS);
    if conn
        .prepare("SELECT 1 FROM usage WHERE folded = 0 AND timestamp_ms < ?1 LIMIT 1 OFFSET ?2")?
        .exists([cutoff, FOLD_ROWS])?
    {
        let tx = crate::db::begin_write(conn)?;
        fold_before(&tx, cutoff)?;
        tx.commit()?;
    }
    Ok(())
}

fn fold_before(conn: &rusqlite::Connection, cutoff: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO usage (timestamp_ms, calls, model, prompt_tokens, completion_tokens,
             cost_usd, cache_read_tokens, cache_write_tokens, reasoning_tokens,
             provider, session_id, background, folded)
         SELECT timestamp_ms / ?2 * ?2, SUM(calls), model, SUM(prompt_tokens),
             SUM(completion_tokens), SUM(cost_usd), SUM(cache_read_tokens),
             SUM(cache_write_tokens), SUM(reasoning_tokens), provider, session_id, background, 1
         FROM usage WHERE folded = 0 AND timestamp_ms < ?1
         GROUP BY timestamp_ms / ?2, model, provider, session_id, background",
        rusqlite::params![cutoff, signed(DAY_MS)],
    )?;
    conn.execute(
        "DELETE FROM usage WHERE folded = 0 AND timestamp_ms < ?1",
        [cutoff],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(model: &str, prompt: u32) -> protocol::RequestUsage {
        protocol::RequestUsage {
            model: model.into(),
            provider: "test".into(),
            background: false,
            tokens_per_sec: None,
            cost_usd: None,
            usage: protocol::TokenUsage {
                prompt_tokens: Some(prompt),
                completion_tokens: Some(1),
                cache_write_tokens: Some(2),
                ..Default::default()
            },
        }
    }

    #[test]
    fn public_reader_exposes_only_usage_view() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        store
            .record_usage("session", &call("example", 23), 1)
            .unwrap();
        let db = store.public_reader().unwrap();
        let tokens: i64 = db
            .query_row(
                "SELECT sum(prompt_tokens) FROM usage WHERE model = ?",
                ["example"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tokens, 23);
        for sql in [
            "SELECT id FROM main.usage",
            "SELECT folded FROM usage",
            "SELECT * FROM sqlite_schema",
            "DELETE FROM usage",
            "PRAGMA query_only=OFF",
            "ATTACH ':memory:' AS other",
        ] {
            assert!(db.prepare(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn folding_preserves_attribution_and_skips_finished_groups() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        for (provider, session, background) in [
            ("a", "s", false),
            ("b", "s", false),
            ("a", "t", false),
            ("a", "s", true),
        ] {
            for ms in [1, 2] {
                let request = protocol::RequestUsage {
                    provider: provider.into(),
                    background,
                    ..call("shared", 10)
                };
                store.record_usage(session, &request, ms).unwrap();
            }
        }
        let db = store.connect().unwrap();
        fold_before(&db, 100).unwrap();
        fold_before(&db, 100).unwrap();
        let reader = store.public_reader().unwrap();
        let groups: i64 = reader
            .query_row("SELECT count(model) FROM usage WHERE calls = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(groups, 4);
        let tokens: i64 = reader.query_row("SELECT SUM(prompt_tokens) FROM usage WHERE provider = 'a' AND session_id = 's' AND background = 0", [], |r| r.get(0)).unwrap();
        assert_eq!(tokens, 20);
    }

    #[test]
    fn folding_keeps_totals_calls_days_and_the_last_day_exact() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let now = 100 * DAY_MS + 5;
        // Seed the backlog in one statement rather than reopening the store per call.
        store.connect().unwrap().execute(
            "WITH RECURSIVE seq(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n < ?1)
             INSERT INTO usage (timestamp_ms, calls, model, prompt_tokens, completion_tokens, cache_write_tokens, cost_usd)
             SELECT ?2 + n, 1, 'a', 10, 0, 2, 0.5 FROM seq",
            rusqlite::params![FOLD_ROWS, signed(90 * DAY_MS)],
        ).unwrap();
        store
            .record_usage("s", &call("b", 40), 91 * DAY_MS)
            .unwrap();
        store
            .record_usage("s", &call("a", 50), 99 * DAY_MS + 7)
            .unwrap();
        store.record_usage("s", &call("a", 60), now).unwrap();

        // A failed rollup must neither lose the new call nor duplicate old ones.
        let mut conn = store.connect().unwrap();
        conn.execute_batch("CREATE TEMP TRIGGER stop_rollup BEFORE DELETE ON usage BEGIN SELECT RAISE(ABORT, 'busy'); END").unwrap();
        assert!(fold_pending(&mut conn, 100).is_err());
        drop(conn);
        store.writer("s").unwrap().maintain_usage(signed(now));

        let db = store.public_reader().unwrap();
        let sums = db.query_row(
            "SELECT SUM(calls), SUM(prompt_tokens), SUM(cache_write_tokens), SUM(cost_usd) FROM usage",
            [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, f64>(3)?)),
        ).unwrap();
        let seeded = FOLD_ROWS + 1;
        assert_eq!(
            sums,
            (
                seeded + 3,
                seeded * 10 + 150,
                (seeded + 3) * 2,
                seeded as f64 * 0.5
            )
        );
        let days = db
            .prepare("SELECT timestamp_ms, model, calls FROM usage ORDER BY timestamp_ms")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? as u64,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            days,
            [
                (90 * DAY_MS, "a".to_owned(), FOLD_ROWS as u64 + 1),
                (91 * DAY_MS, "b".to_owned(), 1),
                (99 * DAY_MS + 7, "a".to_owned(), 1),
                (now, "a".to_owned(), 1),
            ]
        );
    }
}
