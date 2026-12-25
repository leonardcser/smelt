use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};

use crate::error::{Result, StoreError};
use crate::Store;

/// Versions only grow, so a file of another schema is never misread.
pub const SCHEMA_VERSION: i32 = 4;
/// The oldest schema whose builds can still read and write this one. Sessions
/// that already run keep going while a newer build upgrades the database, so
/// raise this only when their queries would fail or damage the new schema.
const OLDEST_COMPATIBLE_SCHEMA: i32 = 4;
/// `PRAGMA application_id` of a smelt database: "smlt".
const APPLICATION_ID: i32 = 0x736d_6c74;
const SCHEMA: &str = include_str!("schema.sql");
/// SQLite keeps a checkpointed WAL at its largest size unless this caps it.
const WAL_SIZE_LIMIT: i64 = 1024 * 1024;
/// Checkpoint before the WAL outgrows its size limit, in 4 KiB pages.
const WAL_CHECKPOINT_PAGES: i64 = WAL_SIZE_LIMIT / 4096;

/// Opens the shared database, creating or upgrading its schema if needed.
/// Unsupported schemas are refused without writing to the database.
pub(crate) fn open(store: &Store) -> Result<Connection> {
    let path = &store.database_path();
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(store.resolved_database_path()?, flags)?;
    restrict_permissions(path)?;
    conn.busy_timeout(store.busy_timeout)?;
    conn.set_prepared_statement_cache_capacity(64);
    // Plans do not depend on bound values, so binding new ones never prepares
    // a cached statement again.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
    match schema_of(&conn)? {
        (APPLICATION_ID, SCHEMA_VERSION..) => require_compatible(&conn)?,
        (0, 0) => {
            // Auto-vacuum must be chosen before WAL and the first table.
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
            initialize(&conn)?;
        }
        (APPLICATION_ID, 3) => initialize(&conn)?,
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
    enable_wal(&conn, store.busy_timeout)?;
    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
    conn.pragma_update(None, "wal_autocheckpoint", WAL_CHECKPOINT_PAGES)?;
    Ok(conn)
}

/// The database's `(application_id, user_version)`, read in one statement so
/// a schema another process commits meanwhile shows whole or not at all.
fn schema_of(conn: &Connection) -> Result<(i32, i32)> {
    Ok(conn.query_row(
        "SELECT application_id, user_version FROM pragma_application_id, pragma_user_version",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Whether the database already has this build's schema.
pub(crate) fn is_current(conn: &Connection) -> Result<bool> {
    Ok(schema_of(conn)? == (APPLICATION_ID, SCHEMA_VERSION))
}

/// Fails unless this build can use the database, which a newer build may have
/// upgraded meanwhile.
fn require_compatible(conn: &Connection) -> Result<()> {
    let (_, found) = schema_of(conn)?;
    if found == SCHEMA_VERSION {
        return Ok(());
    }
    let oldest: i32 = conn.query_row("SELECT oldest_schema FROM compatibility", [], |row| {
        row.get(0)
    })?;
    if oldest <= SCHEMA_VERSION {
        return Ok(());
    }
    Err(StoreError::UnsupportedSchema {
        found,
        expected: SCHEMA_VERSION,
    })
}

/// Starts a write once no other process writes. A connection can outlive the
/// schema it opened, so every write starts here.
pub(crate) fn begin_write(conn: &mut Connection) -> Result<Transaction<'_>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_compatible(&tx)?;
    Ok(tx)
}

/// Recheck the schema after taking the write lock: another process may have
/// finished creating or upgrading the database while we waited.
fn initialize(conn: &Connection) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    match schema_of(&tx)? {
        (APPLICATION_ID, SCHEMA_VERSION..) => return require_compatible(&tx),
        (0, 0) if !tx.prepare("SELECT 1 FROM sqlite_schema")?.exists([])? => {
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        }
        // COMPAT(usage-schema-3): preserve sessions and unattributed usage.
        (APPLICATION_ID, 3) => tx.execute_batch(
            "ALTER TABLE usage ADD COLUMN provider TEXT;
             ALTER TABLE usage ADD COLUMN session_id TEXT;
             ALTER TABLE usage ADD COLUMN background INTEGER;
             ALTER TABLE usage ADD COLUMN folded INTEGER NOT NULL DEFAULT 0;
             CREATE INDEX usage_pending ON usage (timestamp_ms) WHERE folded = 0;",
        )?,
        (_, found) => {
            return Err(StoreError::UnsupportedSchema {
                found,
                expected: SCHEMA_VERSION,
            })
        }
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS compatibility (oldest_schema INTEGER NOT NULL);
         DELETE FROM compatibility;",
    )?;
    tx.execute(
        "INSERT INTO compatibility (oldest_schema) VALUES (?1)",
        [OLDEST_COMPATIBLE_SCHEMA],
    )?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Switches a new database to WAL. The switch upgrades a read lock to an
/// exclusive one, so two processes making it at once deadlock and SQLite fails
/// one of them at once instead of calling the busy handler. That one released
/// its lock, so it retries until the winner finishes or `busy_timeout` ends.
fn enable_wal(conn: &Connection, busy_timeout: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + busy_timeout;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())) {
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            result => return Ok(result?),
        }
    }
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

    #[cfg(unix)]
    #[test]
    fn state_directory_may_be_reached_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let store = Store::new(link.join("smelt"));
        store.public_reader().unwrap();
        assert!(real.join("smelt/smelt.db").exists());

        let elsewhere = dir.path().join("elsewhere.db");
        std::fs::rename(real.join("smelt/smelt.db"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, real.join("smelt/smelt.db")).unwrap();
        assert!(open(&store).is_err());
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
    fn processes_creating_the_database_at_once_all_open_it() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::new(dir.path());
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                let opens: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            open(&store).map(drop)
                        })
                    })
                    .collect();
                for open in opens {
                    open.join().unwrap().unwrap();
                }
            });
        }
    }

    #[test]
    fn upgrading_usage_preserves_unattributed_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let conn = Connection::open(store.database_path()).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 3;
            CREATE TABLE usage (id INTEGER PRIMARY KEY, timestamp_ms INTEGER, calls INTEGER,
                model TEXT, prompt_tokens INTEGER, completion_tokens INTEGER, cost_usd REAL,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER);
            INSERT INTO usage (timestamp_ms, calls, model) VALUES (1, 42, 'shared');",
        )
        .unwrap();
        drop(conn);
        let db = store.public_reader().unwrap();
        let calls: i64 = db
            .query_row(
                "SELECT calls FROM usage WHERE provider IS NULL
            AND session_id IS NULL AND background IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(calls, 42);
        assert_eq!(
            schema_of(&open(&store).unwrap()).unwrap(),
            (APPLICATION_ID, SCHEMA_VERSION)
        );
    }

    #[test]
    fn a_newer_schema_works_until_it_drops_support_for_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut running = open(&store).unwrap();
        let upgrade = |oldest: i32| {
            let conn = Connection::open(store.database_path()).unwrap();
            conn.execute("UPDATE compatibility SET oldest_schema = ?1", [oldest])
                .unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        };

        upgrade(SCHEMA_VERSION);
        open(&store).unwrap();
        store.public_reader().unwrap();
        begin_write(&mut running).unwrap();

        upgrade(SCHEMA_VERSION + 1);
        for refused in [
            open(&store).map(drop),
            store.public_reader().map(drop),
            begin_write(&mut running).map(drop),
        ] {
            assert!(matches!(
                refused,
                Err(StoreError::UnsupportedSchema { found, expected })
                    if found == SCHEMA_VERSION + 1 && expected == SCHEMA_VERSION
            ));
        }
    }

    #[test]
    fn other_databases_are_refused_without_writing() {
        for setup in [
            "PRAGMA user_version = 3; CREATE TABLE sessions (id TEXT);",
            "CREATE TABLE notes (body TEXT);",
            "PRAGMA application_id = 1936551028; PRAGMA user_version = 99;
             CREATE TABLE compatibility (oldest_schema INTEGER NOT NULL);
             INSERT INTO compatibility VALUES (99);",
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
