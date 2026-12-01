use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::error::{Result, StoreError};
use crate::Store;

pub const SCHEMA_VERSION: i32 = 3;
/// The oldest schema [`upgrade`] brings to [`SCHEMA_VERSION`]. Versions only
/// grow, so an older file is refused, never misread.
// COMPAT(schema-0.8-upgrade): raise to `SCHEMA_VERSION` with the upgrade's removal.
const OLDEST_UPGRADABLE_VERSION: i32 = 1;
/// `PRAGMA application_id` of a smelt database: "smlt".
const APPLICATION_ID: i32 = 0x736d_6c74;
const SCHEMA: &str = include_str!("schema.sql");
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// SQLite keeps a checkpointed WAL at its largest size unless this caps it.
const WAL_SIZE_LIMIT: i64 = 1024 * 1024;
/// Checkpoint before the WAL outgrows its size limit, in 4 KiB pages.
const WAL_CHECKPOINT_PAGES: i64 = WAL_SIZE_LIMIT / 4096;

/// Opens the shared database, creating it and its schema on first use and
/// upgrading an earlier schema. A file with another schema is refused without
/// writing to it.
pub(crate) fn open(store: &Store) -> Result<Connection> {
    let path = &store.database_path();
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(path, flags)?;
    restrict_permissions(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_prepared_statement_cache_capacity(64);
    match schema_of(&conn)? {
        (APPLICATION_ID, SCHEMA_VERSION) => {}
        (APPLICATION_ID, version)
            if (OLDEST_UPGRADABLE_VERSION..SCHEMA_VERSION).contains(&version) =>
        {
            upgrade(&conn)?
        }
        (0, 0) => create(&conn)?,
        (application_id, version) => {
            return Err(StoreError::UnsupportedSchema {
                found: if application_id == APPLICATION_ID {
                    version
                } else {
                    0
                },
                expected: SCHEMA_VERSION,
            })
        }
    }
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
    conn.pragma_update(None, "wal_autocheckpoint", WAL_CHECKPOINT_PAGES)?;
    Ok(conn)
}

fn schema_of(conn: &Connection) -> Result<(i32, i32)> {
    Ok((
        conn.query_row("PRAGMA application_id", [], |row| row.get(0))?,
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))?,
    ))
}

/// Upgrades an earlier schema, unless another process did while this one
/// waited for the write lock.
///
/// COMPAT(schema-0.8-upgrade): schema 1 is what 0.8 releases write, schema 2
/// what development builds after them wrote.
///
/// - Schema 2 adds `history.chain`, which some 0.8 releases already created;
///   rows without it keep NULL.
/// - Schema 3 gives `session_values` and `side_rows` a rowid and adds
///   `sessions.preview`. These tables are small, so rebuilding them is quick.
fn upgrade(conn: &Connection) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        let version = match schema_of(conn)? {
            (APPLICATION_ID, SCHEMA_VERSION) => return Ok(()),
            (APPLICATION_ID, version)
                if (OLDEST_UPGRADABLE_VERSION..SCHEMA_VERSION).contains(&version) =>
            {
                version
            }
            (_, found) => {
                return Err(StoreError::UnsupportedSchema {
                    found,
                    expected: SCHEMA_VERSION,
                })
            }
        };
        if version < 2 && !has_column(conn, "history", "chain")? {
            conn.execute_batch("ALTER TABLE history ADD COLUMN chain BLOB")?;
        }
        conn.execute_batch(
            "CREATE TABLE session_values_v3 (
                 sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
                 name TEXT NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (sid, name)
             );
             INSERT INTO session_values_v3 SELECT sid, name, value FROM session_values;
             DROP TABLE session_values;
             ALTER TABLE session_values_v3 RENAME TO session_values;
             CREATE TABLE side_rows_v3 (
                 sid INTEGER NOT NULL REFERENCES sessions (sid) ON DELETE CASCADE,
                 tbl INTEGER NOT NULL,
                 key INTEGER NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (sid, tbl, key)
             );
             INSERT INTO side_rows_v3 SELECT sid, tbl, key, value FROM side_rows;
             DROP TABLE side_rows;
             ALTER TABLE side_rows_v3 RENAME TO side_rows;",
        )?;
        if !has_column(conn, "sessions", "preview")? {
            conn.execute_batch("ALTER TABLE sessions ADD COLUMN preview TEXT")?;
        }
        conn.execute_batch(
            "UPDATE sessions SET preview = (
                 SELECT substr(value, 1, 512) FROM session_values v
                 WHERE v.sid = sessions.sid AND v.name = 'first_user_message')",
        )?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |row| row.get::<_, i64>(0),
    )? > 0)
}

/// Creates the schema in a new database, unless another process did while this
/// one waited for the write lock.
fn create(conn: &Connection) -> Result<()> {
    // Auto-vacuum must be chosen before WAL and the first table.
    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        match schema_of(conn)? {
            (0, 0) => {}
            (APPLICATION_ID, SCHEMA_VERSION) => return Ok(()),
            (_, found) => {
                return Err(StoreError::UnsupportedSchema {
                    found,
                    expected: SCHEMA_VERSION,
                })
            }
        }
        let tables: i64 =
            conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
        if tables > 0 {
            return Err(StoreError::UnsupportedSchema {
                found: 0,
                expected: SCHEMA_VERSION,
            });
        }
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "application_id", APPLICATION_ID)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    }
    Ok(())
}

/// Returns up to `pages` free pages, or all of them, to the file system. The
/// pragma frees one page per step, so it must run to completion.
pub(crate) fn incremental_vacuum(conn: &Connection, pages: Option<u32>) -> Result<()> {
    let sql = match pages {
        Some(pages) => format!("PRAGMA incremental_vacuum({pages})"),
        None => "PRAGMA incremental_vacuum".to_owned(),
    };
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.raw_query();
    while rows.next()?.is_some() {}
    Ok(())
}

pub(crate) fn session_key(conn: &Connection, session_id: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT sid FROM sessions WHERE id = ?1")?
        .query_row([session_id], |row| row.get(0))
        .optional()?)
}

pub(crate) fn require_session_key(conn: &Connection, session_id: &str) -> Result<i64> {
    session_key(conn, session_id)?.ok_or_else(|| StoreError::NotFound {
        session_id: session_id.to_owned(),
    })
}

pub fn create_private_dir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn restrict_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode != 0o600 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Converts a stored nonnegative integer.
pub(crate) fn unsigned(value: i64) -> u64 {
    value.max(0) as u64
}

pub(crate) fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Fails when `sql` scans a table or walks a whole session's primary key
/// instead of seeking an index that matches its filter.
#[cfg(test)]
pub(crate) fn assert_query_seeks(sql: &str) {
    let dir = tempfile::tempdir().unwrap();
    let conn = open(&Store::new(dir.path())).unwrap();
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    // Unbound parameters plan as NULL, which keeps the same index choice.
    let mut rows = stmt.raw_query();
    let mut plan = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        plan.push(row.get::<_, String>(3).unwrap());
    }
    for step in &plan {
        assert!(
            !step.starts_with("SCAN") && !step.ends_with("(sid=?)"),
            "{sql}\nplans {plan:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_database_uses_incremental_auto_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&Store::new(dir.path())).unwrap();
        let mode: i32 = conn
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, 2);
    }

    #[test]
    fn incremental_vacuum_returns_every_requested_page() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&Store::new(dir.path())).unwrap();
        conn.execute_batch(
            "CREATE TABLE filler (body BLOB);
             INSERT INTO filler VALUES (zeroblob(4 * 1024 * 1024));
             DROP TABLE filler;",
        )
        .unwrap();
        let free = || -> i64 {
            conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))
                .unwrap()
        };
        let before = free();
        incremental_vacuum(&conn, Some(100)).unwrap();
        assert_eq!(free(), before - 100);
        incremental_vacuum(&conn, None).unwrap();
        assert_eq!(free(), 0);
    }

    #[test]
    fn wal_stays_near_its_size_limit_while_writing() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&Store::new(dir.path())).unwrap();
        conn.execute_batch("CREATE TABLE filler (body BLOB)")
            .unwrap();
        let wal = dir.path().join("smelt.db-wal");
        let mut largest = 0;
        for _ in 0..200 {
            conn.execute("INSERT INTO filler VALUES (zeroblob(65536))", [])
                .unwrap();
            largest = largest.max(std::fs::metadata(&wal).unwrap().len());
        }
        // 200 saves of 64 KiB write 12.5 MiB in all.
        assert!(
            largest <= 2 * WAL_SIZE_LIMIT as u64,
            "WAL reached {largest} bytes"
        );
    }

    #[test]
    fn other_databases_are_refused_without_writing() {
        for setup in [
            "PRAGMA user_version = 3; CREATE TABLE sessions (id TEXT);",
            "CREATE TABLE notes (body TEXT);",
            "PRAGMA application_id = 1936551028; PRAGMA user_version = 99;",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::new(dir.path());
            Connection::open(store.database_path())
                .unwrap()
                .execute_batch(setup)
                .unwrap();
            let before = fs::read(store.database_path()).unwrap();
            assert!(
                matches!(open(&store), Err(StoreError::UnsupportedSchema { .. })),
                "{setup}"
            );
            assert_eq!(fs::read(store.database_path()).unwrap(), before, "{setup}");
        }
    }

    #[test]
    fn schema_1_databases_upgrade_with_and_without_the_history_chain() {
        let items = [
            protocol::HistoryItem::user(protocol::Content::text("one")),
            protocol::HistoryItem::note(protocol::HistoryNote::context("cwd")),
            protocol::HistoryItem::user(protocol::Content::text("two")),
        ];
        for downgrade in [
            "PRAGMA user_version = 1",
            "PRAGMA user_version = 1; ALTER TABLE history DROP COLUMN chain",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::new(dir.path());
            for id in ["a", "b"] {
                let identity = crate::SessionIdentity {
                    id: id.into(),
                    created_at: 0,
                    parent_id: None,
                };
                let commit = crate::SessionCommit {
                    history: Some(crate::HistorySuffix {
                        start: 0,
                        items: items.to_vec(),
                    }),
                    ..Default::default()
                };
                store
                    .writer(id)
                    .unwrap()
                    .commit(&identity, &commit)
                    .unwrap();
            }
            open(&store).unwrap().execute_batch(downgrade).unwrap();
            let conn = open(&store).unwrap();
            assert_eq!(
                schema_of(&conn).unwrap(),
                (APPLICATION_ID, SCHEMA_VERSION),
                "{downgrade}"
            );
            for id in ["a", "b"] {
                let reader = store.reader(id).unwrap();
                for end in 0..=items.len() {
                    assert_eq!(
                        reader.history_chain_before(end as u64).unwrap(),
                        protocol::HistoryChain::of(&items[..end]),
                        "{downgrade}"
                    );
                }
            }
        }
    }

    #[test]
    fn schema_2_databases_upgrade_their_value_tables_and_previews() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let identity = crate::SessionIdentity {
            id: "a".into(),
            created_at: 0,
            parent_id: None,
        };
        let commit = crate::SessionCommit {
            first_user_message: Some(Some("é".repeat(600))),
            turn_metas: Some(crate::SideRows {
                start: 0,
                rows: vec![(0, serde_json::json!({ "turn": 1 }))],
            }),
            ..Default::default()
        };
        store
            .writer("a")
            .unwrap()
            .commit(&identity, &commit)
            .unwrap();
        // The schema 2 layout: value tables without a rowid and no preview.
        open(&store)
            .unwrap()
            .execute_batch(
                "PRAGMA user_version = 2;
                 ALTER TABLE sessions DROP COLUMN preview;
                 CREATE TABLE v2 (sid INTEGER NOT NULL, name TEXT NOT NULL,
                     value TEXT NOT NULL, PRIMARY KEY (sid, name)) WITHOUT ROWID;
                 INSERT INTO v2 SELECT * FROM session_values;
                 DROP TABLE session_values;
                 ALTER TABLE v2 RENAME TO session_values;
                 CREATE TABLE s2 (sid INTEGER NOT NULL, tbl INTEGER NOT NULL,
                     key INTEGER NOT NULL, value TEXT NOT NULL,
                     PRIMARY KEY (sid, tbl, key)) WITHOUT ROWID;
                 INSERT INTO s2 SELECT * FROM side_rows;
                 DROP TABLE side_rows;
                 ALTER TABLE s2 RENAME TO side_rows;",
            )
            .unwrap();

        let conn = open(&store).unwrap();
        assert_eq!(schema_of(&conn).unwrap(), (APPLICATION_ID, SCHEMA_VERSION));
        let without_rowid: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE sql LIKE '%WITHOUT ROWID%'
                     AND name IN ('session_values', 'side_rows')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(without_rowid, 0);
        let listed = store.list(&crate::CatalogQuery::default()).unwrap();
        assert_eq!(listed.sessions[0].first_user_message, Some("é".repeat(512)));
        let state = store.reader("a").unwrap().state().unwrap();
        assert_eq!(state.first_user_message, Some("é".repeat(600)));
        assert_eq!(state.turn_metas, [(0, serde_json::json!({ "turn": 1 }))]);
    }

    #[test]
    fn opening_an_existing_database_does_not_wait_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let writer = open(&store).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        let started = std::time::Instant::now();
        let reader = open(&store).unwrap();
        reader
            .query_row("SELECT count(*) FROM sessions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        writer.execute_batch("ROLLBACK").unwrap();
    }
}
