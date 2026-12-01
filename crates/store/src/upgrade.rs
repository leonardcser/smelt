//! COMPAT(schema-0.8-upgrade): brings a database that 0.8 releases (schema 1)
//! or later development builds (schema 2) wrote to schema 3, in one write
//! transaction, and leaves no row in an older format behind:
//!
//! - `session_values` and `side_rows` get a rowid, and `sessions` its `preview`.
//! - Every history row is rewritten in its current JSON form. That fills the
//!   chains 0.8 releases left out, turns `process_status` and `agent_message`
//!   notes into deliveries, and single tool result attachments into lists.
//! - Transcript records of those notes become delivery records.
//! - `transcript.summary`, which nothing reads, is dropped.

use protocol::{HistoryChain, HistoryItem};
use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use crate::db::{schema_of, APPLICATION_ID, SCHEMA_VERSION};
use crate::document::{self, Owner, RowKey};
use crate::error::{Result, StoreError};
use crate::history::HistoryRow;

/// Upgrades the database unless another process already did.
pub(crate) fn run(conn: &Connection) -> Result<()> {
    let _perf = smelt_perf::perf::begin("store:upgrade");
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        let version = match schema_of(conn)? {
            (APPLICATION_ID, SCHEMA_VERSION) => return Ok(()),
            (APPLICATION_ID, version @ (1 | 2)) => version,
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
        rebuild_value_tables(conn)?;
        rewrite_history(conn)?;
        rewrite_delivery_records(conn)?;
        if has_column(conn, "transcript", "summary")? {
            conn.execute_batch("ALTER TABLE transcript DROP COLUMN summary")?;
        }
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

fn rebuild_value_tables(conn: &Connection) -> Result<()> {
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
    Ok(())
}

/// A history row whose stored form differs from its current one.
struct HistoryUpdate {
    idx: i64,
    users: i64,
    chain: HistoryChain,
    /// The item and its current JSON, when the body changes.
    body: Option<(HistoryItem, Vec<u8>)>,
}

/// Rewritten bodies a pass holds before it writes them.
const PENDING_BODY_BYTES: usize = 64 << 20;

/// Rewrites every history row whose body, chain or user count is not what
/// the current code writes, one bounded chunk of a session at a time.
fn rewrite_history(conn: &Connection) -> Result<()> {
    let sessions = conn
        .prepare("SELECT sid FROM sessions ORDER BY sid")?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut released = Vec::new();
    for sid in sessions {
        let mut walk = HistoryWalk::default();
        loop {
            let (updates, done) = history_updates(conn, sid, &mut walk)?;
            smelt_perf::perf::record_value("store:upgrade:history_updates", updates.len() as u64);
            apply_history_updates(conn, sid, updates, &mut released)?;
            if done {
                break;
            }
        }
    }
    document::collect(conn, released)?;
    Ok(())
}

/// Where a pass over one session's history stands.
#[derive(Default)]
struct HistoryWalk {
    next: i64,
    chain: HistoryChain,
    users: i64,
}

/// The updates of the rows from `walk.next` on, until their rewritten bodies
/// reach [`PENDING_BODY_BYTES`]. Returns whether the session is done.
fn history_updates(
    conn: &Connection,
    sid: i64,
    walk: &mut HistoryWalk,
) -> Result<(Vec<HistoryUpdate>, bool)> {
    let mut stmt = conn.prepare_cached(
        "SELECT idx, body, chain, users FROM history WHERE sid = ?1 AND idx >= ?2 ORDER BY idx",
    )?;
    let mut rows = stmt.query(params![sid, walk.next])?;
    let mut updates = Vec::new();
    let mut pending = 0;
    while let Some(row) = rows.next()? {
        let idx: i64 = row.get(0)?;
        let stored = document::load(conn, row.get_ref(1)?.as_blob()?)?;
        let item: HistoryItem = serde_json::from_slice(&stored)?;
        let json = serde_json::to_vec(&item)?;
        walk.chain = walk.chain.extend_encoded(&item, &json);
        walk.users += i64::from(crate::history::is_user_turn(&item));
        walk.next = idx + 1;
        let stored_chain = row
            .get_ref(2)?
            .as_blob_or_null()?
            .and_then(HistoryChain::from_bytes);
        let body_changed = json != *stored;
        if body_changed || stored_chain != Some(walk.chain) || row.get::<_, i64>(3)? != walk.users {
            pending += if body_changed { json.len() } else { 0 };
            updates.push(HistoryUpdate {
                idx,
                users: walk.users,
                chain: walk.chain,
                body: body_changed.then_some((item, json)),
            });
            if pending >= PENDING_BODY_BYTES {
                return Ok((updates, false));
            }
        }
    }
    Ok((updates, true))
}

fn apply_history_updates(
    conn: &Connection,
    sid: i64,
    updates: Vec<HistoryUpdate>,
    released: &mut Vec<i64>,
) -> Result<()> {
    let mut set_chain = conn
        .prepare_cached("UPDATE history SET users = ?3, chain = ?4 WHERE sid = ?1 AND idx = ?2")?;
    let mut set_body = conn.prepare_cached(
        "UPDATE history SET users = ?3, chain = ?4, user_turn = ?5, visible = ?6,
             note_kind = ?7, context = ?8, mode = ?9, base_mode = ?10, text_bytes = ?11,
             body = ?12
         WHERE sid = ?1 AND idx = ?2",
    )?;
    let mut release = conn.prepare_cached(
        "DELETE FROM blob_refs WHERE sid = ?1 AND tbl = ?2 AND key = ?3 RETURNING blob",
    )?;
    let mut text_bytes = 0_i64;
    for update in updates {
        let chain = update.chain.as_bytes().as_slice();
        let Some((item, json)) = update.body else {
            set_chain.execute(params![sid, update.idx, update.users, chain])?;
            continue;
        };
        let old_bytes: i64 = conn.query_row(
            "SELECT text_bytes FROM history WHERE sid = ?1 AND idx = ?2",
            params![sid, update.idx],
            |row| row.get(0),
        )?;
        for blob in release.query_map(params![sid, Owner::History as i64, update.idx], |row| {
            row.get(0)
        })? {
            released.push(blob?);
        }
        let body = document::store(
            conn,
            RowKey {
                sid,
                owner: Owner::History,
                key: update.idx,
            },
            &json,
        )?;
        let row = HistoryRow::of(&item);
        set_body.execute(params![
            sid,
            update.idx,
            update.users,
            chain,
            row.user_turn,
            row.visible,
            row.note_kind,
            row.context,
            row.mode,
            row.base_mode,
            json.len() as i64,
            body,
        ])?;
        text_bytes += json.len() as i64 - old_bytes;
    }
    if text_bytes != 0 {
        conn.execute(
            "UPDATE sessions SET text_bytes = max(text_bytes + ?2, 0) WHERE sid = ?1",
            params![sid, text_bytes],
        )?;
    }
    Ok(())
}

/// Turns the transcript records of `process_status` and `agent_message`
/// notes into delivery records.
fn rewrite_delivery_records(conn: &Connection) -> Result<()> {
    let records = conn
        .prepare(
            "SELECT sid, idx, payload FROM transcript
             WHERE kind IN ('process_status', 'agent_message')",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut released = Vec::new();
    for (sid, idx, payload) in records {
        let (block, origin, tool_state) = crate::transcript::decode_payload(conn, &payload)?;
        let block = delivery_block(&block)?;
        let row = RowKey {
            sid,
            owner: Owner::Transcript,
            key: idx,
        };
        let mut release = conn.prepare_cached(
            "DELETE FROM blob_refs WHERE sid = ?1 AND tbl = ?2 AND key = ?3 RETURNING blob",
        )?;
        for blob in release.query_map(params![sid, Owner::Transcript as i64, idx], |row| {
            row.get(0)
        })? {
            released.push(blob?);
        }
        let payload = crate::transcript::encode_payload(
            conn,
            row,
            &block,
            origin.as_deref(),
            tool_state.as_deref(),
        )?;
        conn.prepare_cached(
            "UPDATE transcript SET kind = 'delivery', payload = ?3 WHERE sid = ?1 AND idx = ?2",
        )?
        .execute(params![sid, idx, payload])?;
    }
    document::collect(conn, released)?;
    Ok(())
}

/// A `ProcessStatus` or `AgentMessage` block as the `Delivery` block that
/// replaced both: `output` became `body`, and events have new names.
fn delivery_block(json: &str) -> Result<String> {
    let mut block: Map<String, Value> = serde_json::from_str(json)?;
    let Some(mut fields) = ["ProcessStatus", "AgentMessage"]
        .into_iter()
        .find_map(|name| block.remove(name))
    else {
        return Ok(json.to_owned());
    };
    if let Value::Object(fields) = &mut fields {
        if let Some(output) = fields.remove("output") {
            fields.insert("body".into(), output);
        }
        if let Some(event) = fields.remove("event") {
            let event: protocol::DeliveryEvent = serde_json::from_value(event)?;
            fields.insert("event".into(), serde_json::to_value(event)?);
        }
    }
    block.insert("Delivery".into(), fields);
    Ok(serde_json::to_string(&block)?)
}

#[cfg(test)]
mod tests {
    use protocol::{AssistantStep, Content, HistoryNote, ToolInvocation, ToolOutcome};
    use serde_json::json;

    use super::*;
    use crate::{HistorySuffix, SessionCommit, SessionIdentity, Store, StoredTranscriptBlock};

    fn identity(id: &str) -> SessionIdentity {
        SessionIdentity {
            id: id.into(),
            created_at: 0,
            parent_id: None,
        }
    }

    fn history(items: &[HistoryItem]) -> SessionCommit {
        SessionCommit {
            history: Some(HistorySuffix {
                start: 0,
                items: items.to_vec(),
            }),
            ..Default::default()
        }
    }

    fn record(kind: &str, block_json: &str) -> StoredTranscriptBlock {
        StoredTranscriptBlock {
            block_idx: 0,
            history_idx: Some(0),
            kind: kind.into(),
            tool_call_id: None,
            tool_name: None,
            content_hash: String::new(),
            estimated_text_bytes: 4,
            indexed_text: "done".into(),
            block_json: block_json.into(),
            origin_json: None,
            tool_state_json: None,
            tool_render_revision: 0,
        }
    }

    /// A raw document cell holding `json`.
    fn raw(json: &Value) -> Vec<u8> {
        let mut cell = vec![0];
        cell.extend_from_slice(json.to_string().as_bytes());
        cell
    }

    /// Renames the object key `from` to `to` wherever it appears.
    fn rename_key(value: &mut Value, from: &str, to: &str, wrap: impl Fn(Value) -> Value + Copy) {
        match value {
            Value::Object(map) => {
                if let Some(found) = map.remove(from) {
                    map.insert(to.into(), wrap(found));
                }
                map.values_mut().for_each(|v| rename_key(v, from, to, wrap));
            }
            Value::Array(items) => items.iter_mut().for_each(|v| rename_key(v, from, to, wrap)),
            _ => {}
        }
    }

    #[test]
    fn upgrades_wait_until_no_other_process_has_a_session_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let items = [HistoryItem::user(Content::text("one"))];
        for id in ["a", "b"] {
            store
                .writer(id)
                .unwrap()
                .commit(&identity(id), &history(&items))
                .unwrap();
        }
        store
            .connect()
            .unwrap()
            .execute_batch("PRAGMA user_version = 2")
            .unwrap();

        // Another process owns session "b".
        let open = crate::lock::SessionLock::acquire(&store, "b").unwrap();
        match store.connect() {
            Err(StoreError::UpgradeBlocked { session_ids }) => assert_eq!(session_ids, ["b"]),
            other => panic!("expected a blocked upgrade, got {:?}", other.map(drop)),
        }
        drop(open);
        let conn = store.connect().unwrap();
        assert_eq!(schema_of(&conn).unwrap(), (APPLICATION_ID, SCHEMA_VERSION));
    }

    #[test]
    fn schema_1_databases_upgrade_with_and_without_the_history_chain() {
        let items = [
            HistoryItem::user(Content::text("one")),
            HistoryItem::note(HistoryNote::context("cwd")),
            HistoryItem::user(Content::text("two")),
        ];
        for downgrade in [
            "PRAGMA user_version = 1",
            "PRAGMA user_version = 1; ALTER TABLE history DROP COLUMN chain",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::new(dir.path());
            for id in ["a", "b"] {
                store
                    .writer(id)
                    .unwrap()
                    .commit(&identity(id), &history(&items))
                    .unwrap();
            }
            store.connect().unwrap().execute_batch(downgrade).unwrap();
            let conn = store.connect().unwrap();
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
                        HistoryChain::of(&items[..end]),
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
        let commit = SessionCommit {
            first_user_message: Some(Some("é".repeat(600))),
            turn_metas: Some(crate::SideRows {
                start: 0,
                rows: vec![(0, json!({ "turn": 1 }))],
            }),
            ..Default::default()
        };
        store
            .writer("a")
            .unwrap()
            .commit(&identity("a"), &commit)
            .unwrap();
        // The schema 2 layout: value tables without a rowid and no preview.
        store
            .connect()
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

        let conn = store.connect().unwrap();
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
        assert_eq!(state.turn_metas, [(0, json!({ "turn": 1 }))]);
    }

    #[test]
    fn old_rows_are_rewritten_in_their_current_form() {
        let outcome: ToolOutcome = serde_json::from_value(json!({
            "content": "attached",
            "is_error": false,
            "attachments": [{
                "modality": "image",
                "mime": "image/png",
                "data_url": "data:image/png;base64,AAAA",
            }],
        }))
        .unwrap();
        let tool_step = HistoryItem::assistant(AssistantStep::with_invocations(
            None,
            None,
            Vec::new(),
            vec![ToolInvocation {
                call_id: "call".into(),
                name: "read".into(),
                arguments: "{}".into(),
                result: outcome,
                elapsed_ms: None,
                called_at_ms: None,
                provider: None,
            }],
        ));
        let delivery = HistoryItem::note(HistoryNote::Delivery {
            text: "process ended".into(),
            event: protocol::DeliveryEvent::ProcessEnded {
                process_id: "p1".into(),
                termination: protocol::JobTermination::Exited,
                exit_code: None,
                ended_at_ms: None,
            },
            body: "output".into(),
        });
        let items = [
            HistoryItem::user(Content::text("question")),
            tool_step,
            delivery.clone(),
            HistoryItem::user(Content::text("again")),
        ];
        let new_block = json!({ "Delivery": {
            "text": "process ended",
            "event": { "event": "process_ended", "process_id": "p1", "termination": "exited" },
            "body": { "text": "output" },
        }});
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut commit = history(&items);
        commit.transcript = Some(crate::TranscriptRecordChanges::replace_from(
            0,
            vec![record("delivery", &new_block.to_string())],
        ));
        store
            .writer("a")
            .unwrap()
            .commit(&identity("a"), &commit)
            .unwrap();

        // Write the rows as 0.8 did: a single attachment, old note and event
        // names, an old transcript block, and no chains.
        let conn = store.connect().unwrap();
        let mut old_tool = serde_json::to_value(&items[1]).unwrap();
        rename_key(&mut old_tool, "attachments", "attachment", |list| {
            list[0].clone()
        });
        let mut old_note = serde_json::to_value(&delivery).unwrap();
        old_note["note_kind"] = json!("process_status");
        rename_key(&mut old_note, "body", "output", |v| v);
        if let Some(event) = old_note.get_mut("event") {
            event["event"] = json!("background_process_completed");
        }
        let old_block = json!({ "ProcessStatus": {
            "text": "process ended",
            "event": {
                "event": "background_process_completed",
                "process_id": "p1",
                "termination": "exited",
            },
            "output": { "text": "output" },
        }});
        let mut old_payload = vec![0];
        old_payload.extend_from_slice(format!("{old_block}\n\n").as_bytes());
        conn.execute_batch(
            "ALTER TABLE transcript ADD COLUMN summary BLOB NOT NULL DEFAULT X'';
             ALTER TABLE history DROP COLUMN chain;
             ALTER TABLE history ADD COLUMN chain BLOB;",
        )
        .unwrap();
        conn.execute(
            "UPDATE history SET body = ?1 WHERE idx = 1",
            [raw(&old_tool)],
        )
        .unwrap();
        conn.execute(
            "UPDATE history SET body = ?1, note_kind = 'process_status' WHERE idx = 2",
            [raw(&old_note)],
        )
        .unwrap();
        conn.execute(
            "UPDATE transcript SET kind = 'process_status', payload = ?1",
            [old_payload],
        )
        .unwrap();
        conn.execute_batch("PRAGMA user_version = 2").unwrap();
        drop(conn);

        let conn = store.connect().unwrap();
        assert!(!has_column(&conn, "transcript", "summary").unwrap());
        let reader = store.reader("a").unwrap();
        assert_eq!(reader.history_range(0, 4).unwrap(), items);
        for end in 0..=items.len() {
            assert_eq!(
                reader.history_chain_before(end as u64).unwrap(),
                HistoryChain::of(&items[..end])
            );
        }
        let stored: Vec<(Vec<u8>, Option<String>)> = conn
            .prepare("SELECT body, note_kind FROM history ORDER BY idx")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (item, (body, _)) in items.iter().zip(&stored) {
            let body = document::load(&conn, body).unwrap();
            assert_eq!(*body, serde_json::to_vec(item).unwrap());
        }
        assert_eq!(stored[2].1.as_deref(), Some("delivery"));
        let record = &reader.transcript_range(0, 1).unwrap()[0];
        assert_eq!(record.kind, "delivery");
        assert_eq!(
            serde_json::from_str::<Value>(&record.block_json).unwrap(),
            new_block
        );
    }
}
