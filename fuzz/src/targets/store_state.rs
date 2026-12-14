//! State-machine fuzzing for session storage shared by several smelt processes.
//!
//! Two processes, each with its own `Store` handle, writers and retained
//! readers, and a foreign SQLite connection standing in for a third process
//! caught mid-transaction, run on one thread in the order the input gives.
//! Every handle fails at once instead of waiting for a lock, so the model
//! predicts each busy outcome exactly. Saves can stay open while other steps
//! run, and readers can hold one snapshot across them.
//!
//! A model of what is durable checks every session through both processes,
//! the catalog, ownership, forks, request audits, the WAL size and finally the
//! database itself.

use std::path::{Path, PathBuf};
use std::time::Duration;

use arbitrary::Arbitrary;
use protocol::request_log::{RequestAuditPayloadMode, RequestLogEntry};
use protocol::{AssistantStep, Content, HistoryChain, HistoryItem};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use smelt_store::{
    CatalogQuery, CatalogSession, HistorySuffix, SessionCommit, SessionIdentity, SessionMetadata,
    SessionReader, SessionWriter, SideRows, Store, StoreError, StoreHead, StoredTranscriptBlock,
    TranscriptRecordChanges, TranscriptRecordOp, SCHEMA_VERSION,
};

const IDS: [&str; 3] = [
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
];
/// Steps run per input, counting the ones nested in held saves and snapshots.
const MAX_STEPS: usize = 48;
const MAX_ITEMS: usize = 8;
const MAX_TEXT_CHARS: usize = 96;
/// Repeats of an 8-byte word in a large text, past the store's 8 KiB blob split.
const LARGE_TEXT_REPEATS: usize = 1100;
const SIDE_TABLES: usize = 4;
const WIDTHS: [u16; 3] = [20, 80, 240];
/// The documented 1 MiB WAL cap, plus room for the save that crosses it.
const WAL_BOUND: u64 = 2 * 1024 * 1024;

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
pub struct Input {
    ops: Vec<Op>,
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Op {
    Step(Step),
    Hold(Hold),
}

/// A lock held while other steps run.
#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Hold {
    /// `by` saves `commits` as one batch and keeps the write lock while
    /// `during` runs, then commits the batch or drops it.
    Batch {
        by: Proc,
        id: Id,
        commits: Vec<CommitInput>,
        during: Vec<Step>,
        commit: bool,
    },
    /// `by` reads `id` on one snapshot before and after `during` runs.
    Snapshot { by: Proc, id: Id, during: Vec<Step> },
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Step {
    /// Takes ownership of a session.
    Open {
        by: Proc,
        id: Id,
    },
    /// Releases ownership.
    Close {
        by: Proc,
        id: Id,
    },
    /// The process exits and starts again with a new store handle.
    Restart {
        by: Proc,
    },
    Commit {
        by: Proc,
        id: Id,
        commit: CommitInput,
    },
    InvalidSuffix {
        by: Proc,
        id: Id,
        transcript: bool,
    },
    Audit {
        by: Proc,
        id: Id,
    },
    /// Forks through the owner's writer when `owned`, else through the store.
    Fork {
        by: Proc,
        from: Id,
        to: Id,
        owned: bool,
        at: u8,
    },
    /// Deletes through the writer when `by` owns the session, else through the store.
    Delete {
        by: Proc,
        id: Id,
    },
    /// Reads a session through the reader `by` kept from an earlier read when
    /// `retained`, else through a new reader that it then keeps.
    Read {
        by: Proc,
        id: Id,
        retained: bool,
    },
    Catalog {
        by: Proc,
        page: u8,
    },
    Backup {
        by: Proc,
    },
    Foreign(Foreign),
}

/// Steps of the foreign connection.
#[derive(Arbitrary, Clone, Copy, Debug, Serialize, Deserialize)]
enum Foreign {
    /// Begins a read transaction and keeps its snapshot.
    Read,
    /// Takes the write lock.
    Write,
    /// Ends its transaction.
    End,
    Checkpoint,
    /// A newer smelt marks the database with a later schema; every new
    /// connection must refuse it. The step then restores the version.
    NewerSchema,
}

#[derive(Arbitrary, Clone, Copy, Debug, Serialize, Deserialize)]
enum Proc {
    A,
    B,
}

#[derive(Arbitrary, Clone, Copy, Debug, Serialize, Deserialize)]
enum Id {
    S0,
    S1,
    S2,
}

impl Proc {
    fn index(self) -> usize {
        self as usize
    }
}

impl Id {
    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
struct CommitInput {
    history: Option<(u8, Vec<Entry>)>,
    transcript: Option<Vec<RecordInput>>,
    side: Option<(u8, u8, u8)>,
    title: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    first_user_message: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    checkpoint: Option<Option<u8>>,
    /// The save's `updated_at`, and the creation time of a session it creates.
    #[serde(default)]
    at: u8,
}

/// Keeps `Some(None)` distinct from `None` in JSON: an absent field is `None`
/// and an explicit `null` is `Some(None)`.
mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(
        value: &Option<Option<T>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(inner) => inner.serialize(s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum RecordInput {
    Truncate(u8),
    Put(u8, Entry),
    Insert(u8, Entry),
    Remove(u8),
}

#[derive(Arbitrary, Debug, Serialize, Deserialize)]
enum Entry {
    User(String),
    Assistant(String),
    /// A text past the blob split, one of four, so rows and sessions share it.
    Large(u8),
}

/// What a durable session holds.
#[derive(Clone, Debug, Default)]
struct Session {
    /// Which creation of this id it is, so a reader can tell its session from
    /// a later one.
    generation: u64,
    parent: Option<String>,
    created_at: i64,
    metadata: SessionMetadata,
    first_user_message: Option<String>,
    checkpoint: Option<serde_json::Value>,
    history: Vec<HistoryItem>,
    side: [Vec<(u64, serde_json::Value)>; SIDE_TABLES],
    transcript: Vec<StoredTranscriptBlock>,
    requests: u64,
}

impl Session {
    fn text_bytes(&self) -> u64 {
        self.history
            .iter()
            .map(|item| serde_json::to_vec(item).expect("encode history").len() as u64)
            .sum()
    }

    fn catalog(&self, id: &str) -> CatalogSession {
        CatalogSession {
            id: id.to_owned(),
            parent_id: self.parent.clone(),
            title: self.metadata.title.clone(),
            slug: None,
            first_user_message: self.first_user_message.clone(),
            cwd: None,
            mode: None,
            reasoning_effort: None,
            model: None,
            fast_mode: None,
            context_tokens: None,
            history_len: self.history.len() as u64,
            text_bytes: self.text_bytes(),
            created_at: self.created_at,
            updated_at: self.metadata.updated_at,
        }
    }

    fn identity(&self, id: &str) -> SessionIdentity {
        SessionIdentity {
            id: id.to_owned(),
            created_at: self.created_at,
            parent_id: self.parent.clone(),
        }
    }
}

/// One smelt process.
struct Process {
    store: Store,
    writers: [Option<SessionWriter>; 3],
    /// Readers kept between reads, with the generation they opened.
    readers: [Option<(u64, SessionReader)>; 3],
}

impl Process {
    fn new(root: &Path) -> Self {
        Self {
            store: store(root),
            writers: Default::default(),
            readers: Default::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lock {
    None,
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Ok,
    Busy,
    Owned,
    NotFound,
    AlreadyExists,
    InvalidSuffix,
    NewerSchema,
}

struct World {
    _temp: tempfile::TempDir,
    root: PathBuf,
    processes: [Process; 2],
    foreign: Option<Connection>,
    foreign_lock: Lock,
    /// The durable sessions.
    sessions: [Option<Session>; 3],
    owners: [Option<Proc>; 3],
    /// Whether the database schema exists.
    initialized: bool,
    /// Saves holding the write lock.
    batches: usize,
    /// Readers holding a snapshot.
    snapshots: usize,
    /// A save landed while a snapshot kept the WAL from restarting.
    wal_pinned: bool,
    generations: u64,
    backups: u32,
    steps: usize,
}

pub fn run(input: Input) {
    let mut world = World::new();
    for op in input.ops {
        if world.steps >= MAX_STEPS {
            break;
        }
        match op {
            Op::Step(step) => world.step(step),
            Op::Hold(Hold::Batch {
                by,
                id,
                commits,
                during,
                commit,
            }) => world.batch(by, id, commits, during, commit),
            Op::Hold(Hold::Snapshot { by, id, during }) => world.snapshot(by, id, during),
        }
        world.check_wal();
    }
    world.finish();
}

fn store(root: &Path) -> Store {
    Store::new(root).with_busy_timeout(Duration::ZERO)
}

impl World {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create store fuzz tempdir");
        let root = temp.path().join("state");
        Self {
            processes: [Process::new(&root), Process::new(&root)],
            root,
            _temp: temp,
            foreign: None,
            foreign_lock: Lock::None,
            sessions: Default::default(),
            owners: [None; 3],
            initialized: false,
            batches: 0,
            snapshots: 0,
            wal_pinned: false,
            generations: 0,
            backups: 0,
            steps: 0,
        }
    }

    /// A lock of the foreign connection keeps a new database from being created.
    fn creation_blocked(&self) -> bool {
        !self.initialized && self.foreign_lock != Lock::None
    }

    /// Another connection holds the write lock.
    fn writes_blocked(&self) -> bool {
        self.batches > 0 || self.foreign_lock == Lock::Write || self.creation_blocked()
    }

    /// A connection that got past the creation check left the schema in place.
    fn connected(&mut self) {
        if !self.creation_blocked() {
            self.initialized = true;
        }
    }

    fn wrote(&mut self) {
        if self.snapshots > 0 || self.foreign_lock == Lock::Read {
            self.wal_pinned = true;
        }
    }

    fn install(&mut self, i: usize, mut session: Session) {
        if self.sessions[i].is_none() {
            self.generations += 1;
            session.generation = self.generations;
        }
        self.sessions[i] = Some(session);
        self.wrote();
    }

    fn step(&mut self, step: Step) {
        if self.steps >= MAX_STEPS {
            return;
        }
        self.steps += 1;
        match step {
            Step::Open { by, id } => self.open(by, id.index()),
            Step::Close { by, id } => {
                if self.processes[by.index()].writers[id.index()]
                    .take()
                    .is_some()
                {
                    self.owners[id.index()] = None;
                }
            }
            Step::Restart { by } => {
                let process = &mut self.processes[by.index()];
                for (i, writer) in process.writers.iter_mut().enumerate() {
                    if writer.take().is_some() {
                        self.owners[i] = None;
                    }
                }
                *process = Process::new(&self.root);
            }
            Step::Commit { by, id, commit } => self.commit(by, id.index(), commit),
            Step::InvalidSuffix { by, id, transcript } => {
                self.invalid_suffix(by, id.index(), transcript)
            }
            Step::Audit { by, id } => self.audit(by, id.index()),
            Step::Fork {
                by,
                from,
                to,
                owned,
                at,
            } => self.fork(by, from.index(), to.index(), owned, i64::from(at)),
            Step::Delete { by, id } => self.delete(by, id.index()),
            Step::Read { by, id, retained } => self.read(by, id.index(), retained),
            Step::Catalog { by, page } => self.catalog(by, page),
            Step::Backup { by } => self.backup(by),
            Step::Foreign(step) => self.foreign(step),
        }
        self.check();
    }

    fn open(&mut self, by: Proc, i: usize) {
        let expected = predict(&[
            (self.owners[i].is_some(), Outcome::Owned),
            (self.creation_blocked(), Outcome::Busy),
        ]);
        let opened = self.processes[by.index()].store.writer(IDS[i]);
        if let Some(writer) = expect(opened, expected, "open writer") {
            self.initialized = true;
            self.owners[i] = Some(by);
            self.processes[by.index()].writers[i] = Some(writer);
        }
    }

    fn commit(&mut self, by: Proc, i: usize, input: CommitInput) {
        if self.processes[by.index()].writers[i].is_none() {
            return;
        }
        let expected = predict(&[(self.writes_blocked(), Outcome::Busy)]);
        let (next, commit) = build_commit(self.sessions[i].as_ref(), input);
        let Some(writer) = self.processes[by.index()].writers[i].as_mut() else {
            return;
        };
        let before = writer.head();
        let saved = writer.commit(&next.identity(IDS[i]), &commit);
        match expect(saved, expected, "commit") {
            Some(head) => {
                assert_head(head, Some(&next));
                self.install(i, next);
            }
            None => assert_eq!(writer.head(), before, "a failed commit moved the head"),
        }
    }

    fn invalid_suffix(&mut self, by: Proc, i: usize, transcript: bool) {
        let expected = predict(&[(self.writes_blocked(), Outcome::Busy)]);
        let expected = if expected == Outcome::Ok {
            Outcome::InvalidSuffix
        } else {
            expected
        };
        let session = self.sessions[i].clone().unwrap_or_default();
        let Some(writer) = self.processes[by.index()].writers[i].as_mut() else {
            return;
        };
        let mut commit = SessionCommit {
            metadata: SessionMetadata {
                title: Some("rejected".into()),
                ..session.metadata.clone()
            },
            ..Default::default()
        };
        if transcript {
            let start = session.transcript.len() + 1;
            commit.transcript = Some(TranscriptRecordChanges {
                ops: vec![TranscriptRecordOp::Put {
                    idx: start as u64,
                    record: transcript_record(start, Entry::User("gap".into())),
                }],
            });
        } else {
            commit.history = Some(HistorySuffix {
                start: session.history.len() as u64 + 1,
                items: vec![history_item(Entry::User("gap".into()))],
            });
        }
        let before = writer.head();
        let saved = writer.commit(&session.identity(IDS[i]), &commit);
        expect(saved, expected, "commit with a gap");
        assert_eq!(writer.head(), before, "a rejected commit moved the head");
    }

    fn audit(&mut self, by: Proc, i: usize) {
        let expected = predict(&[
            (self.sessions[i].is_none(), Outcome::NotFound),
            (self.writes_blocked(), Outcome::Busy),
        ]);
        let Some(writer) = self.processes[by.index()].writers[i].as_mut() else {
            return;
        };
        let appended = writer.append_request(&request(), RequestAuditPayloadMode::Full);
        if expect(appended, expected, "append request audit").is_some() {
            self.sessions[i].as_mut().expect("audited session").requests += 1;
            self.wrote();
        }
    }

    fn fork(&mut self, by: Proc, from: usize, to: usize, owned: bool, at: i64) {
        if owned && self.processes[by.index()].writers[from].is_none() {
            return;
        }
        let expected = predict(&[
            (self.owners[to].is_some(), Outcome::Owned),
            (self.creation_blocked(), Outcome::Busy),
            (self.writes_blocked(), Outcome::Busy),
            (self.sessions[from].is_none(), Outcome::NotFound),
            (self.sessions[to].is_some(), Outcome::AlreadyExists),
        ]);
        if expected != Outcome::Owned {
            self.connected();
        }
        let process = &mut self.processes[by.index()];
        let forked = match process.writers[from].as_mut().filter(|_| owned) {
            Some(writer) => writer.fork_to(IDS[to], at, &process.store),
            None => process.store.fork(IDS[from], IDS[to], at),
        };
        if let Some(head) = expect(forked, expected, "fork") {
            let source = self.sessions[from].as_ref().expect("fork source");
            assert_head(head, Some(source));
            let mut copy = source.clone();
            copy.parent = Some(IDS[from].to_owned());
            copy.created_at = at;
            copy.metadata.updated_at = at;
            copy.requests = 0;
            self.install(to, copy);
        }
    }

    fn delete(&mut self, by: Proc, i: usize) {
        let owned = self.processes[by.index()].writers[i].is_some();
        let expected = predict(&[
            (!owned && self.owners[i].is_some(), Outcome::Owned),
            (self.creation_blocked(), Outcome::Busy),
            (self.writes_blocked(), Outcome::Busy),
            (self.sessions[i].is_none(), Outcome::NotFound),
        ]);
        if expected != Outcome::Owned {
            self.connected();
        }
        let process = &mut self.processes[by.index()];
        let deleted = match process.writers[i].take() {
            Some(writer) => {
                // The writer is gone whatever the outcome.
                self.owners[i] = None;
                writer.delete(&process.store)
            }
            None => process.store.delete(IDS[i]),
        };
        if expect(deleted, expected, "delete session").is_some() {
            self.sessions[i] = None;
            self.wrote();
            assert!(!self.processes[by.index()]
                .store
                .session_artifact_dir(IDS[i])
                .exists());
        }
    }

    fn read(&mut self, by: Proc, i: usize, retained: bool) {
        if retained {
            if let Some((generation, reader)) = &self.processes[by.index()].readers[i] {
                self.check_reader(i, *generation, reader, &self.processes[by.index()].store);
                return;
            }
        }
        let expected = predict(&[
            (self.creation_blocked(), Outcome::Busy),
            (self.sessions[i].is_none(), Outcome::NotFound),
        ]);
        let opened = self.processes[by.index()].store.reader(IDS[i]);
        self.connected();
        if let Some(reader) = expect(opened, expected, "open reader") {
            let session = self.sessions[i].as_ref().expect("read session");
            assert_reader(&reader, &self.processes[by.index()].store, IDS[i], session);
            self.processes[by.index()].readers[i] = Some((session.generation, reader));
        }
    }

    /// A reader kept across later steps reads its own session while it lives,
    /// and never another session after it is gone.
    fn check_reader(&self, i: usize, generation: u64, reader: &SessionReader, store: &Store) {
        match &self.sessions[i] {
            Some(session) if session.generation == generation => {
                assert_reader(reader, store, IDS[i], session)
            }
            _ => {
                if let Ok(state) = reader.state() {
                    assert_eq!(
                        state.identity.id, IDS[i],
                        "a reader of a deleted session read another session"
                    );
                }
            }
        }
    }

    fn catalog(&mut self, by: Proc, page: u8) {
        let store = &self.processes[by.index()].store;
        let limit = u32::from(page % 3) + 1;
        let mut query = CatalogQuery {
            limit,
            ..CatalogQuery::default()
        };
        let expected = predict(&[(self.creation_blocked(), Outcome::Busy)]);
        let Some(first) = expect(store.list(&query), expected, "list sessions") else {
            return;
        };
        self.connected();
        let store = &self.processes[by.index()].store;
        let mut listed = first.sessions;
        let mut cursor = first.next_cursor;
        while let Some(next) = cursor {
            query.cursor = Some(next);
            let page = store.list(&query).expect("list next page");
            assert!(page.sessions.len() <= limit as usize);
            listed.extend(page.sessions);
            cursor = page.next_cursor;
        }
        assert_eq!(listed, self.expected_catalog(), "paged session list");
        for (i, id) in IDS.iter().enumerate() {
            let expected = self.sessions[i].as_ref().map(|session| session.catalog(id));
            assert_eq!(store.session(id).expect("catalog session"), expected);
        }
        let ids: Vec<String> = IDS
            .iter()
            .zip(&self.sessions)
            .filter(|(_, session)| session.is_some())
            .map(|(id, _)| (*id).to_owned())
            .collect();
        assert_eq!(store.ids_with_prefix("", 8).expect("ids with prefix"), ids);
    }

    fn expected_catalog(&self) -> Vec<CatalogSession> {
        let mut sessions: Vec<CatalogSession> = IDS
            .iter()
            .zip(&self.sessions)
            .filter_map(|(id, session)| session.as_ref().map(|session| session.catalog(id)))
            .collect();
        sessions.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
        sessions
    }

    fn backup(&mut self, by: Proc) {
        self.backups += 1;
        let backup_root = self._temp.path().join(format!("backup-{}", self.backups));
        std::fs::create_dir(&backup_root).expect("create backup root");
        let copy = store(&backup_root);
        let expected = predict(&[(self.creation_blocked(), Outcome::Busy)]);
        let store = &self.processes[by.index()].store;
        let backed_up = store.backup_to(&copy.database_path());
        if expect(backed_up, expected, "back up store").is_none() {
            assert!(
                !copy.database_path().exists(),
                "a failed backup left a file"
            );
            return;
        }
        self.connected();
        let store = &self.processes[by.index()].store;
        assert!(store.backup_to(&copy.database_path()).is_err());
        self.check_sessions(&copy);
    }

    fn foreign(&mut self, step: Foreign) {
        let conn = self.foreign.get_or_insert_with(|| {
            let path = self.processes[0].store.database_path();
            smelt_store::create_private_dir_all(path.parent().expect("database dir"))
                .expect("create state dir");
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .expect("open foreign connection");
            conn.busy_timeout(Duration::ZERO)
                .expect("foreign busy timeout");
            conn
        });
        match (step, self.foreign_lock) {
            (Foreign::Read, Lock::None) => {
                conn.execute_batch("BEGIN").expect("foreign begin");
                conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("foreign read");
                self.foreign_lock = Lock::Read;
            }
            (Foreign::Write, Lock::None) => {
                let began = conn.execute_batch("BEGIN IMMEDIATE");
                if self.batches > 0 {
                    assert!(is_busy(
                        &began.expect_err("foreign write lock while a save holds it")
                    ));
                } else {
                    began.expect("foreign write lock");
                    self.foreign_lock = Lock::Write;
                }
            }
            (Foreign::End, Lock::Read | Lock::Write) => {
                conn.execute_batch("COMMIT").expect("foreign commit");
                self.foreign_lock = Lock::None;
            }
            (Foreign::Checkpoint, Lock::None) => {
                let checkpointed = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    row.get::<_, i64>(0)
                });
                if let Err(error) = checkpointed {
                    assert!(is_busy(&error), "foreign checkpoint: {error}");
                }
            }
            (Foreign::NewerSchema, Lock::None) if self.initialized => {
                let newer = conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1);
                if self.batches > 0 {
                    assert!(is_busy(
                        &newer.expect_err("schema change while a save holds the lock")
                    ));
                    return;
                }
                newer.expect("mark a newer schema");
                for process in &self.processes {
                    expect(
                        process.store.exists(IDS[0]),
                        Outcome::NewerSchema,
                        "find a session in a newer schema",
                    );
                    expect(
                        process.store.list(&CatalogQuery::default()),
                        Outcome::NewerSchema,
                        "list sessions in a newer schema",
                    );
                    expect(
                        process.store.reader(IDS[0]).map(drop),
                        Outcome::NewerSchema,
                        "read a session in a newer schema",
                    );
                }
                conn.pragma_update(None, "user_version", SCHEMA_VERSION)
                    .expect("restore the schema version");
            }
            _ => {}
        }
    }

    fn batch(
        &mut self,
        by: Proc,
        id: Id,
        commits: Vec<CommitInput>,
        during: Vec<Step>,
        commit: bool,
    ) {
        self.steps += 1;
        let i = id.index();
        let Some(mut writer) = self.processes[by.index()].writers[i].take() else {
            return;
        };
        let mut next = self.sessions[i].clone();
        let identity = match (&next, commits.first()) {
            (Some(session), _) => session.identity(IDS[i]),
            (None, first) => SessionIdentity {
                id: IDS[i].to_owned(),
                created_at: first.map_or(0, |input| i64::from(input.at)),
                parent_id: None,
            },
        };
        let blocked = self.writes_blocked();
        match writer.batch(&identity) {
            Err(error) => assert!(
                blocked && error.is_transient(),
                "begin batch: {error}, blocked: {blocked}"
            ),
            Ok(mut batch) => {
                assert!(
                    !blocked,
                    "a batch began while another connection held the write lock"
                );
                self.batches += 1;
                let mut applied = false;
                for input in commits.into_iter().take(MAX_ITEMS) {
                    let (model, commit) = build_commit(next.as_ref(), input);
                    let head = batch.apply(&commit).expect("apply batch commit");
                    assert_head(head, Some(&model));
                    next = Some(model);
                    applied = true;
                }
                for step in during {
                    self.step(step);
                }
                self.batches -= 1;
                if commit {
                    let head = batch.commit().expect("commit batch");
                    if let Some(next) = next.filter(|_| applied) {
                        assert_head(head, Some(&next));
                        self.install(i, next);
                    }
                }
            }
        }
        assert_head(writer.head(), self.sessions[i].as_ref());
        self.processes[by.index()].writers[i] = Some(writer);
        self.check();
    }

    fn snapshot(&mut self, by: Proc, id: Id, during: Vec<Step>) {
        self.steps += 1;
        let i = id.index();
        let expected = predict(&[
            (self.creation_blocked(), Outcome::Busy),
            (self.sessions[i].is_none(), Outcome::NotFound),
        ]);
        let store = self.processes[by.index()].store.clone();
        let opened = store.reader(IDS[i]);
        self.connected();
        let Some(reader) = expect(opened, expected, "open snapshot reader") else {
            return;
        };
        let start = self.sessions[i].clone().expect("snapshot session");
        reader
            .read_snapshot(|reader| {
                assert_reader(reader, &store, IDS[i], &start);
                self.snapshots += 1;
                for step in during {
                    self.step(step);
                }
                self.snapshots -= 1;
                assert_reader(reader, &store, IDS[i], &start);
                Ok(())
            })
            .expect("read snapshot");
    }

    /// Every writer and retained reader agrees with the durable model, and so
    /// does a new reader of every session.
    fn check(&self) {
        for process in &self.processes {
            for (i, writer) in process.writers.iter().enumerate() {
                if let Some(writer) = writer {
                    assert_eq!(writer.exists(), self.sessions[i].is_some());
                    assert_head(writer.head(), self.sessions[i].as_ref());
                }
            }
            for (i, reader) in process.readers.iter().enumerate() {
                if let Some((generation, reader)) = reader {
                    self.check_reader(i, *generation, reader, &process.store);
                }
            }
        }
        if self.initialized {
            self.check_sessions(&self.processes[self.steps % 2].store);
        }
    }

    fn check_sessions(&self, store: &Store) {
        for (i, session) in self.sessions.iter().enumerate() {
            match session {
                Some(session) => {
                    let reader = store.reader(IDS[i]).expect("open reader");
                    assert_reader(&reader, store, IDS[i], session);
                }
                None => assert!(!store.exists(IDS[i]).expect("check missing session")),
            }
        }
    }

    /// The WAL stays near its cap unless a snapshot kept it from restarting.
    fn check_wal(&mut self) {
        if self.foreign_lock == Lock::Read {
            return;
        }
        let wal = self.processes[0]
            .store
            .database_path()
            .with_extension("db-wal");
        let size = std::fs::metadata(wal).map_or(0, |metadata| metadata.len());
        if size <= WAL_BOUND {
            self.wal_pinned = false;
        } else {
            assert!(self.wal_pinned, "the WAL grew to {size} bytes");
        }
    }

    /// Ends every handle, then checks what a later process finds.
    fn finish(mut self) {
        if let Some(conn) = &self.foreign {
            if self.foreign_lock != Lock::None {
                conn.execute_batch("COMMIT").expect("foreign commit");
            }
        }
        self.foreign = None;
        for process in &mut self.processes {
            *process = Process::new(&self.root);
        }
        if !self.initialized {
            return;
        }
        let later = store(&self.root);
        self.check_sessions(&later);
        assert_eq!(
            later
                .list(&CatalogQuery::default())
                .expect("list sessions")
                .sessions,
            self.expected_catalog()
        );
        assert!(later
            .integrity_issues()
            .expect("integrity check")
            .is_empty());

        let conn = Connection::open(later.database_path()).expect("open database");
        let issues: Vec<String> = conn
            .prepare("PRAGMA integrity_check")
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("integrity check");
        assert_eq!(issues, ["ok"]);
        let dangling: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .expect("foreign key check");
        assert_eq!(dangling, 0, "rows refer to missing rows");
        let unreferenced = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT count(*) FROM blobs
                 WHERE NOT EXISTS (SELECT 1 FROM blob_refs WHERE blob = blobs.id)",
                [],
                |row| row.get(0),
            )
            .expect("count unreferenced blobs")
        };
        assert_eq!(
            unreferenced(&conn),
            0,
            "blobs outlived every row holding them"
        );

        for (i, session) in self.sessions.iter().enumerate() {
            if session.is_some() {
                later.delete(IDS[i]).expect("delete session");
            }
        }
        assert!(later
            .list(&CatalogQuery::default())
            .expect("list sessions")
            .sessions
            .is_empty());
        let blobs: i64 = conn
            .query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))
            .expect("count blobs");
        assert_eq!(blobs, 0, "deleting every session left blobs");
    }
}

fn predict(rules: &[(bool, Outcome)]) -> Outcome {
    rules
        .iter()
        .find(|(applies, _)| *applies)
        .map_or(Outcome::Ok, |(_, outcome)| *outcome)
}

fn outcome_of(error: &StoreError) -> Option<Outcome> {
    if error.is_transient() {
        return Some(Outcome::Busy);
    }
    match error {
        StoreError::Owned { .. } => Some(Outcome::Owned),
        StoreError::NotFound { .. } => Some(Outcome::NotFound),
        StoreError::AlreadyExists { .. } => Some(Outcome::AlreadyExists),
        StoreError::InvalidSuffix { .. } => Some(Outcome::InvalidSuffix),
        StoreError::UnsupportedSchema { found, expected }
            if *found == SCHEMA_VERSION + 1 && *expected == SCHEMA_VERSION =>
        {
            Some(Outcome::NewerSchema)
        }
        _ => None,
    }
}

#[track_caller]
fn expect<T>(result: smelt_store::Result<T>, expected: Outcome, what: &str) -> Option<T> {
    match result {
        Ok(value) => {
            assert_eq!(expected, Outcome::Ok, "{what} succeeded");
            Some(value)
        }
        Err(error) => {
            assert_eq!(outcome_of(&error), Some(expected), "{what}: {error}");
            None
        }
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::DatabaseBusy
    )
}

#[track_caller]
fn assert_head(head: StoreHead, session: Option<&Session>) {
    let (history, transcript) = session.map_or((0, 0), |session| {
        (session.history.len(), session.transcript.len())
    });
    assert_eq!(head.history_len.as_usize(), history, "history length");
    assert_eq!(
        head.transcript_record_count.as_usize(),
        transcript,
        "transcript record count"
    );
}

/// Applies `input` to `current`, or to a new session, and returns the result
/// with the commit that saves it.
fn build_commit(current: Option<&Session>, input: CommitInput) -> (Session, SessionCommit) {
    let at = i64::from(input.at);
    let mut model = current.cloned().unwrap_or_else(|| Session {
        created_at: at,
        ..Session::default()
    });
    let mut commit = SessionCommit {
        metadata: SessionMetadata {
            updated_at: at,
            ..model.metadata.clone()
        },
        ..Default::default()
    };
    if let Some(title) = input.title {
        commit.metadata.title = Some(clip(title));
    }
    if let Some((keep, entries)) = input.history {
        let start = usize::from(keep) % (model.history.len() + 1);
        let items: Vec<HistoryItem> = entries
            .into_iter()
            .take(MAX_ITEMS)
            .map(history_item)
            .collect();
        model.history.truncate(start);
        model.history.extend(items.iter().cloned());
        commit.history = Some(HistorySuffix {
            start: start as u64,
            items,
        });
    }
    if let Some(inputs) = input.transcript {
        let mut ops = Vec::new();
        for (block_idx, input) in inputs.into_iter().take(MAX_ITEMS).enumerate() {
            let len = model.transcript.len();
            let op = match input {
                RecordInput::Truncate(at) => {
                    let len = usize::from(at) % (len + 1);
                    model.transcript.truncate(len);
                    TranscriptRecordOp::Truncate { len: len as u64 }
                }
                RecordInput::Put(at, entry) => {
                    let idx = usize::from(at) % (len + 1);
                    let record = transcript_record(block_idx, entry);
                    if idx == len {
                        model.transcript.push(record.clone());
                    } else {
                        model.transcript[idx] = record.clone();
                    }
                    TranscriptRecordOp::Put {
                        idx: idx as u64,
                        record,
                    }
                }
                RecordInput::Insert(at, entry) => {
                    let idx = usize::from(at) % (len + 1);
                    let record = transcript_record(block_idx, entry);
                    model.transcript.insert(idx, record.clone());
                    TranscriptRecordOp::Insert {
                        idx: idx as u64,
                        record,
                    }
                }
                RecordInput::Remove(_) if len == 0 => continue,
                RecordInput::Remove(at) => {
                    let idx = usize::from(at) % len;
                    model.transcript.remove(idx);
                    TranscriptRecordOp::Remove { idx: idx as u64 }
                }
            };
            ops.push(op);
        }
        commit.transcript = Some(TranscriptRecordChanges { ops });
    }
    if let Some((table, start, count)) = input.side {
        let table = usize::from(table) % SIDE_TABLES;
        let start = u64::from(start % 32);
        let rows: Vec<(u64, serde_json::Value)> = (0..u64::from(count % 6))
            .map(|offset| {
                (
                    start + offset * 2,
                    serde_json::json!({ "row": start + offset }),
                )
            })
            .collect();
        model.side[table].retain(|(key, _)| *key < start);
        model.side[table].extend(rows.iter().cloned());
        let suffix = Some(SideRows { start, rows });
        match table {
            0 => commit.turn_metas = suffix,
            1 => commit.metadata_snapshots = suffix,
            2 => commit.context_snapshots = suffix,
            _ => commit.checkpoint_events = suffix,
        }
    }
    if let Some(message) = input.first_user_message {
        let message = message.map(clip);
        model.first_user_message = message.clone();
        commit.first_user_message = Some(message);
    }
    if let Some(checkpoint) = input.checkpoint {
        let checkpoint = checkpoint.map(|at| serde_json::json!({ "first_live_index": at }));
        model.checkpoint = checkpoint.clone();
        commit.checkpoint = Some(checkpoint);
    }
    model.metadata = commit.metadata.clone();
    (model, commit)
}

/// Reads all of `session` through `reader` and checks it against the model.
fn assert_reader(reader: &SessionReader, store: &Store, id: &str, session: &Session) {
    let state = reader.state().expect("read state");
    assert_eq!(state.identity.id, id);
    assert_eq!(state.identity.parent_id, session.parent);
    assert_eq!(state.identity.created_at, session.created_at);
    assert_eq!(state.metadata, session.metadata);
    assert_eq!(state.first_user_message, session.first_user_message);
    assert_eq!(state.checkpoint, session.checkpoint);
    assert_head(state.head, Some(session));
    assert_eq!(state.history_text_bytes, session.text_bytes());
    let side = [
        &state.turn_metas,
        &state.metadata_snapshots,
        &state.context_snapshots,
        &state.checkpoint_events,
    ];
    for (stored, expected) in side.into_iter().zip(&session.side) {
        let mut expected = expected.clone();
        expected.sort_by_key(|(key, _)| *key);
        assert_eq!(stored, &expected);
    }

    let history_len = session.history.len() as u64;
    assert_eq!(
        reader.history_range(0, history_len).expect("read history"),
        session.history
    );
    assert_eq!(
        reader
            .history_chain_before(history_len)
            .expect("history chain"),
        HistoryChain::of(&session.history)
    );
    let record_count = session.transcript.len() as u64;
    assert_eq!(
        reader
            .transcript_range(0, record_count)
            .expect("read transcript"),
        session.transcript
    );
    assert_eq!(
        reader.catalog_session().expect("catalog entry"),
        session.catalog(id)
    );

    let stats = reader.storage_stats(store).expect("storage stats");
    assert_eq!(stats.history_rows, history_len);
    assert_eq!(stats.transcript_rows, record_count);
    assert_eq!(stats.history_text_bytes, session.text_bytes());
    assert_eq!(stats.request_rows, session.requests);
    for (idx, record) in session.transcript.iter().enumerate() {
        assert_eq!(
            reader
                .transcript_extent_profile((idx..idx + 1).into())
                .expect("record extent"),
            record.extent_profile(),
            "the cumulative rows of record {idx}"
        );
    }
    for width in WIDTHS {
        let expected: u64 = session
            .transcript
            .iter()
            .map(|record| record.extent_profile().estimated_rows(width))
            .sum();
        assert_eq!(
            reader
                .transcript_total_estimated_rows(width)
                .expect("estimate rows"),
            expected
        );
    }
}

fn request() -> RequestLogEntry {
    serde_json::from_value(serde_json::json!({
        "request_id": 1,
        "kind": "turn",
        "timestamp_ms": 1,
        "provider_kind": "openai",
        "api_base": "https://api.example.test",
        "model": "m",
        "url": "u",
        "body": {},
        "attempt": 1
    }))
    .expect("request audit entry")
}

fn large_text(tag: u8) -> String {
    format!("large-{} ", tag % 4).repeat(LARGE_TEXT_REPEATS)
}

/// A large entry is reasoning, which stays out of the search index, so one
/// save never outgrows the WAL cap.
fn history_item(entry: Entry) -> HistoryItem {
    match entry {
        Entry::User(text) => HistoryItem::user(Content::text(clip(text))),
        Entry::Assistant(text) => HistoryItem::Assistant(AssistantStep::terminal(
            Some(Content::text(clip(text))),
            None,
            Vec::new(),
        )),
        Entry::Large(tag) => HistoryItem::Assistant(AssistantStep::terminal(
            Some(Content::text("large")),
            Some(large_text(tag)),
            Vec::new(),
        )),
    }
}

fn transcript_record(block_idx: usize, entry: Entry) -> StoredTranscriptBlock {
    let (kind, text) = match entry {
        Entry::User(text) => ("user", clip(text)),
        Entry::Assistant(text) => ("text", clip(text)),
        Entry::Large(tag) => ("text", large_text(tag)),
    };
    StoredTranscriptBlock {
        block_idx: block_idx as u64,
        history_idx: None,
        kind: kind.into(),
        tool_call_id: None,
        tool_name: None,
        content_hash: format!("{block_idx:016x}"),
        estimated_text_bytes: text.len() as u64,
        indexed_text: text.clone(),
        block_json: serde_json::json!({ "text": text }).to_string(),
        origin_json: None,
        tool_state_json: None,
        tool_render_revision: 0,
    }
}

fn clip(text: String) -> String {
    text.chars().take(MAX_TEXT_CHARS).collect()
}
