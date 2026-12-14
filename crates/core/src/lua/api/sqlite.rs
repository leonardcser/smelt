//! SQLite work runs on blocking workers. Only owned parameters and results cross the Lua boundary.
use crate::lua::{doc::Tier, module::LuaMod, LuaResumeSink, LuaShared};
use mlua::prelude::*;
use rusqlite::{params_from_iter, types::Value, Connection, OpenFlags};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 8 * 1024 * 1024;

fn open(store: &smelt_store::Store, path: Option<&Path>) -> Result<Connection, String> {
    let db = if let Some(path) = path {
        let own = store.database_path();
        if path == own
            || path
                .canonicalize()
                .is_ok_and(|p| own.canonicalize().ok() == Some(p))
        {
            return Err("use smelt.sqlite.smelt() for the smelt database".into());
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(error)?;
        db.execute_batch("PRAGMA trusted_schema=OFF")
            .map_err(error)?;
        db
    } else {
        store.public_reader().map_err(error)?
    };
    db.busy_timeout(Duration::from_secs(1)).map_err(error)?;
    db.set_limit(
        rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
        MAX_BYTES as i32,
    )
    .map_err(error)?;
    Ok(db)
}

struct Statement(String, Vec<Value>);
impl Statement {
    fn parse(pair: LuaTable) -> LuaResult<Self> {
        let mut values = Vec::new();
        if let Some(params) = pair.raw_get::<Option<LuaTable>>(2)? {
            for i in 1..=params.raw_len() {
                values.push(match params.raw_get::<LuaValue>(i)? {
                    LuaValue::Nil => Value::Null,
                    LuaValue::Boolean(b) => Value::Integer(b.into()),
                    LuaValue::Integer(n) => Value::Integer(n),
                    LuaValue::Number(n) => Value::Real(n),
                    LuaValue::String(s) => match s.to_str() {
                        Ok(text) => Value::Text(text.to_string()),
                        Err(_) => Value::Blob(s.as_bytes().to_vec()),
                    },
                    other => {
                        return Err(LuaError::external(format!(
                            "unsupported SQLite parameter: {}",
                            other.type_name()
                        )))
                    }
                });
            }
        }
        Ok(Self(pair.raw_get(1)?, values))
    }

    fn execute(self, db: &Connection) -> rusqlite::Result<usize> {
        let mut stmt = db.prepare(&self.0)?;
        // SQLite classifies COMMIT, ROLLBACK, SAVEPOINT and ATTACH as read-only.
        // Only writes belong here; the batch owns the transaction boundaries.
        if stmt.readonly() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if stmt.column_count() != 0 {
            return Err(rusqlite::Error::ExecuteReturnedResults);
        }
        stmt.execute(params_from_iter(self.1))
    }

    fn query(self, db: &Connection) -> Result<Output, String> {
        let mut stmt = db.prepare(&self.0).map_err(error)?;
        if !stmt.readonly() || stmt.column_count() == 0 {
            return Err("expected a read-only query".into());
        }
        let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        if names.iter().collect::<std::collections::HashSet<_>>().len() != names.len() {
            return Err("duplicate column name; use AS".into());
        }
        let mut cursor = stmt.query(params_from_iter(self.1)).map_err(error)?;
        let mut rows = Vec::new();
        let mut bytes = 0;
        while let Some(row) = cursor.next().map_err(error)? {
            let mut values = Vec::with_capacity(names.len());
            for i in 0..names.len() {
                let value = row.get_ref(i).map_err(error)?;
                bytes += size_of::<Value>()
                    + value
                        .as_bytes_or_null()
                        .ok()
                        .flatten()
                        .map_or(0, <[u8]>::len);
                if rows.len() >= 10000 || bytes > MAX_BYTES {
                    return Err("SQLite result too large; use LIMIT".into());
                }
                values.push(Value::try_from(value).map_err(error)?);
            }
            rows.push(values);
        }
        Ok(Output::Rows(names, rows))
    }
}

fn error(e: impl ToString) -> String {
    e.to_string()
}

enum Output {
    Changed(usize),
    Rows(Vec<String>, Vec<Vec<Value>>),
}
impl Output {
    fn lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        let (names, rows) = match self {
            Self::Changed(n) => return n.into_lua(lua),
            Self::Rows(names, rows) => (names, rows),
        };
        let result = lua.create_table_with_capacity(rows.len(), 0)?;
        for values in rows {
            let row = lua.create_table_with_capacity(0, names.len())?;
            for (name, value) in names.iter().zip(values) {
                let value = match value {
                    Value::Null => continue,
                    Value::Integer(n) => LuaValue::Integer(n),
                    Value::Real(n) => LuaValue::Number(n),
                    Value::Text(s) => LuaValue::String(lua.create_string(s)?),
                    Value::Blob(b) => LuaValue::String(lua.create_string(b)?),
                };
                row.raw_set(name.as_str(), value)?;
            }
            result.raw_push(row)?;
        }
        Ok(LuaValue::Table(result))
    }
}

enum Work {
    Query(Statement),
    Execute(Statement),
    Transaction(Vec<Statement>),
}
impl Work {
    fn run(
        self,
        db: &mut Connection,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Output, String> {
        use std::sync::atomic::Ordering;
        if cancelled.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let start = Instant::now();
        db.progress_handler(
            1000,
            Some(move || {
                cancelled.load(Ordering::Relaxed) || start.elapsed() > Duration::from_secs(5)
            }),
        )
        .map_err(error)?;
        match self {
            Self::Query(stmt) => stmt.query(db),
            Self::Execute(stmt) => write(db, vec![stmt]),
            Self::Transaction(batch) => write(db, batch),
        }
    }
}

fn write(db: &mut Connection, batch: Vec<Statement>) -> Result<Output, String> {
    let tx = db.transaction().map_err(error)?;
    let mut count = 0;
    for statement in batch {
        count += statement.execute(&tx).map_err(error)?;
    }
    tx.commit().map_err(error)?;
    Ok(Output::Changed(count))
}

struct Handle {
    db: Option<Arc<Mutex<Connection>>>,
    sink: LuaResumeSink,
    ledger: bool,
}
impl LuaUserData for Handle {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("close", |_, this, ()| {
            this.db = None;
            Ok(())
        });
        methods.add_method(
            "run",
            |lua, this, (id, op, args): (u64, String, LuaTable)| {
                let db = this
                    .db
                    .clone()
                    .ok_or_else(|| LuaError::external("database closed"))?;
                let work = match op.as_str() {
                    "query" => Work::Query(Statement::parse(args)?),
                    _ if this.ledger => return Err(LuaError::external("read-only database")),
                    "execute" => Work::Execute(Statement::parse(args)?),
                    "transaction" => Work::Transaction(
                        args.sequence_values::<LuaTable>()
                            .map(|v| Statement::parse(v?))
                            .collect::<LuaResult<_>>()?,
                    ),
                    _ => return Err(LuaError::external("unknown operation")),
                };
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = cancelled.clone();
                this.sink.clone().spawn_blocking_with(id, move || {
                    let result = db
                        .lock()
                        .map_err(error)
                        .and_then(|mut db| work.run(&mut db, cancelled));
                    move |lua: &Lua| result.map_err(LuaError::external)?.lua(lua)
                });
                lua.create_function(move |_, ()| {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                })
            },
        );
    }
}

pub(super) fn register(
    lua: &Lua,
    smelt: &LuaTable,
    shared: &Arc<LuaShared>,
    root: &Path,
) -> LuaResult<()> {
    let m = LuaMod::public(
        lua,
        smelt,
        "sqlite",
        "Asynchronous SQLite databases and read-only usage data.",
        Tier::Host,
    )?;
    let store = smelt_store::Store::new(root);
    let shared = shared.clone();
    m.private_live_only_fn(
        "__open",
        &["id", "path"],
        move |_, (id, path): (u64, Option<String>)| {
            let path = path.map(|p| {
                if p == ":memory:" {
                    p.into()
                } else {
                    shared.evaluation_cwd().join(p)
                }
            });
            let sink = shared.resume_sink();
            let store = store.clone();
            sink.clone().spawn_blocking_with(id, move || {
                let db = open(&store, path.as_deref());
                move |lua: &Lua| {
                    lua.create_userdata(Handle {
                        db: Some(Arc::new(Mutex::new(db.map_err(LuaError::external)?))),
                        sink,
                        ledger: path.is_none(),
                    })
                    .map(LuaValue::UserData)
                }
            });
            Ok(())
        },
    )
}
