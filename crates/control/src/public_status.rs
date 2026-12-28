//! Public runtime status. Each process rewrites `<pid>.json` when its status
//! changes and holds an exclusive lock on `<pid>.lock` for its whole life. The
//! OS releases the lock however the process exits, so the lock, not a
//! timestamp or PID, proves liveness and an idle process never has to wake up.

use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const SCHEMA_VERSION: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicState {
    Idle,
    Busy,
    Waiting,
    Completed,
    NeedsAttention,
}

pub use protocol::session::PublicReason;

/// A status record: which process wrote it and when, around what the process
/// reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicStatus {
    pub schema: u32,
    pub app: String,
    pub version: String,
    pub pid: u32,
    pub updated_at_ms: u64,
    /// When the process entered its current `state`.
    pub state_since_ms: u64,
    #[serde(flatten)]
    pub report: StatusReport,
}

/// Stable fields that identify a live session even when its schema differs.
#[derive(Deserialize)]
struct Header {
    schema: u32,
    app: String,
    version: String,
    pid: u32,
    session: HeaderSession,
}

#[derive(Deserialize)]
struct HeaderSession {
    id: String,
}

/// The running smelt processes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub sessions: Vec<PublicStatus>,
    pub incompatible: Vec<Incompatible>,
}

/// A session of another smelt version, whose status this one can't read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incompatible {
    pub pid: u32,
    pub version: String,
    pub session: String,
}

impl std::fmt::Display for Incompatible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { pid, version, .. } = self;
        write!(
            f,
            "process {pid} runs smelt {version}, whose status this version can't read"
        )
    }
}

/// What a process reports about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<LiveControl>,
    /// Other agents can send this session messages, even without control.
    #[serde(default)]
    pub messages: bool,
    /// Whether another terminal can show this session now.
    pub attachable: bool,
    /// The session launched with all it needs. One that failed to launch says
    /// `false` while it ends.
    pub ready: bool,
    /// The process saves what is left and exits. Another can run the session
    /// once it is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ending: bool,
    /// The process that holds the terminal showing the session. Without one,
    /// the session runs in the background.
    #[serde(default)]
    pub window: Option<u32>,
    #[serde(default)]
    pub activity: LiveActivity,
    pub state: PublicState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PublicReason>,
    /// Whether the terminal showing the process has focus.
    pub focused: bool,
    /// Background processes the session runs.
    pub running_procs: u32,
    /// Subagents the session runs.
    pub running_agents: u32,
    pub workspace: PublicWorkspace,
    pub session: PublicSession,
}

/// Session progress, independent of whether commands are accepted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveActivity {
    pub turn: Option<u64>,
    pub last_finished_turn: Option<u64>,
    pub last_finished_at_ms: Option<u64>,
    pub queued: usize,
    pub history_count: usize,
}

/// How a session that accepts local commands decides approvals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveControl {
    pub approvals: bool,
    /// Only the IDs are public. What they ask stays on the control endpoint.
    pub requests: Vec<String>,
}

/// The directory of every control socket. Whoever can reach it speaks as the
/// user, so sandboxed commands must not see it.
#[cfg(unix)]
pub fn control_dir() -> io::Result<PathBuf> {
    let directory = runtime_root().join(format!("smelt-live-{}", smelt_paths::runtime_dir::uid()));
    smelt_paths::runtime_dir::create_private_dir(&directory)?;
    Ok(directory)
}

/// Where a process works.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicWorkspace {
    pub cwd: String,
    /// The Git checkout that contains `cwd`, or `cwd` outside a repository.
    pub root: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// The name of the linked worktree at `root`, if it is one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub worktree: String,
}

/// Queued messages exchanged with one peer while both were live.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerActivity {
    /// Full session ID without a machine name. Identifies the peer, not a route to it.
    pub id: String,
    pub sent: u64,
    pub received: u64,
    pub last_activity_ms: u64,
}

/// The session a process shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSession {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The session that started this one, as it named itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub headless: bool,
    /// Most recently active first. Counts start over after eviction or restart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model that `model` stands for at its provider, if it is an alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    /// The reasoning effort, as the provider calls it, or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    pub created_at_ms: u64,
}

pub struct StatusPublisher {
    pid: u32,
    path: PathBuf,
    lock_path: PathBuf,
    _lock: fs::File,
    last: Option<PublicStatus>,
}

impl StatusPublisher {
    pub fn new() -> io::Result<Self> {
        Self::new_in(&runtime_root(), std::process::id())
    }

    pub fn new_in(runtime_root: &Path, pid: u32) -> io::Result<Self> {
        let dir = status_dir_in(runtime_root);
        fs::create_dir_all(&dir)?;
        let lock_path = dir.join(format!("{pid}.lock"));
        Ok(Self {
            pid,
            path: dir.join(format!("{pid}.json")),
            _lock: acquire_lifetime_lock(&lock_path)?,
            lock_path,
            last: None,
        })
    }

    pub fn publish(&mut self, report: StatusReport) -> io::Result<()> {
        if self.last.as_ref().is_some_and(|last| last.report == report) {
            return Ok(());
        }
        let now = protocol::clock::unix_ms(SystemTime::now());
        let state_since_ms = match &self.last {
            Some(last) if last.report.state == report.state => last.state_since_ms,
            _ => now,
        };
        let status = PublicStatus {
            schema: SCHEMA_VERSION,
            app: "smelt".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: self.pid,
            updated_at_ms: now,
            state_since_ms,
            report,
        };
        write_status(&self.path, &status)?;
        self.last = Some(status);
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StatusPublisher {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(staging_path(&self.path));
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn acquire_lifetime_lock(path: &Path) -> io::Result<fs::File> {
    loop {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::Error(err)) => return Err(err),
            // Readers share the lock for a moment to probe it. A publisher
            // shares it with nobody.
            Err(fs::TryLockError::WouldBlock) => match file.try_lock_shared() {
                Ok(()) => {
                    drop(file);
                    std::thread::yield_now();
                    continue;
                }
                Err(fs::TryLockError::Error(err)) => return Err(err),
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("status lock {} is held", path.display()),
                    ))
                }
            },
        }
        // A reader cleaning up a dead process with this PID removes the file
        // before releasing its probe; once locked, the file can no longer go.
        if path.exists() {
            return Ok(file);
        }
    }
}

enum Liveness {
    Running,
    /// The process is gone. The shared lock is held until this is dropped, so
    /// a new process reusing the PID cannot claim it during cleanup.
    Exited {
        _shared_lock: fs::File,
    },
}

fn probe(pid: u32) -> io::Result<Liveness> {
    let lock = fs::File::open(lock_path_for_pid(pid)).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            not_running(pid)
        } else {
            err
        }
    })?;
    match lock.try_lock_shared() {
        Ok(()) => Ok(Liveness::Exited { _shared_lock: lock }),
        Err(fs::TryLockError::WouldBlock) => Ok(Liveness::Running),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

fn not_running(pid: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("process {pid} is not running"),
    )
}

pub fn read_status_for_pid(pid: u32) -> io::Result<PublicStatus> {
    match probe(pid)? {
        Liveness::Running => read_status_file(pid)?
            .map_err(|other| io::Error::new(io::ErrorKind::InvalidData, other.to_string())),
        Liveness::Exited { .. } => Err(not_running(pid)),
    }
}

fn read_status_file(pid: u32) -> io::Result<Result<PublicStatus, Incompatible>> {
    let data = fs::read_to_string(status_path_for_pid(pid))?;
    let header: Header = serde_json::from_str(&data).map_err(io::Error::other)?;
    if header.app != "smelt" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "status file is not for smelt",
        ));
    }
    if header.pid != pid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "status pid {} does not match requested pid {pid}",
                header.pid
            ),
        ));
    }
    let status = match header.schema {
        SCHEMA_VERSION => serde_json::from_str(&data).ok(),
        _ => None,
    };
    Ok(status.ok_or(Incompatible {
        pid,
        version: header.version,
        session: header.session.id,
    }))
}

pub fn read_all_statuses() -> io::Result<Inventory> {
    let mut inventory = Inventory::default();
    let dir = status_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(inventory),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let Some(pid) = path
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|stem| stem.parse::<u32>().ok())
        else {
            continue;
        };
        match probe(pid) {
            Ok(Liveness::Running) => match read_status_file(pid) {
                Ok(Ok(status)) => inventory.sessions.push(status),
                Ok(Err(other)) => inventory.incompatible.push(other),
                Err(_) => {}
            },
            Ok(Liveness::Exited { .. }) => {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(staging_path(&path));
                let _ = fs::remove_file(lock_path_for_pid(pid));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let _ = fs::remove_file(&path);
            }
            Err(_) => {}
        }
    }
    inventory.sessions.sort_by_key(|status| status.pid);
    inventory.incompatible.sort_by_key(|other| other.pid);
    Ok(inventory)
}

pub fn status_path_for_pid(pid: u32) -> PathBuf {
    status_dir().join(format!("{pid}.json"))
}

fn lock_path_for_pid(pid: u32) -> PathBuf {
    status_dir().join(format!("{pid}.lock"))
}

pub fn status_dir() -> PathBuf {
    status_dir_in(&runtime_root())
}

fn status_dir_in(runtime_root: &Path) -> PathBuf {
    runtime_root.join("smelt").join("status")
}

use smelt_paths::runtime_dir::runtime_root;

/// Replaces the record by rename, so a reader never sees a partial file. The
/// record describes a live process and means nothing after a crash, so it is
/// not synced to disk: publishing must never stall the caller on storage.
fn write_status(path: &Path, status: &PublicStatus) -> io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "status path has no parent"))?;
    fs::create_dir_all(parent)?;
    let data = serde_json::to_vec(status).map_err(io::Error::other)?;
    let staging = staging_path(path);
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&staging)?.write_all(&data)?;
    fs::rename(&staging, path)
}

fn staging_path(path: &Path) -> PathBuf {
    path.with_extension("tmp")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(crate) fn idle() -> StatusReport {
        StatusReport {
            control: None,
            messages: false,
            attachable: false,
            ready: true,
            ending: false,
            window: None,
            activity: LiveActivity::default(),
            state: PublicState::Idle,
            reason: None,
            focused: false,
            running_procs: 0,
            running_agents: 0,
            workspace: PublicWorkspace::default(),
            session: PublicSession::default(),
        }
    }

    fn write_record(pid: u32) {
        write_status(
            &status_path_for_pid(pid),
            &PublicStatus {
                schema: SCHEMA_VERSION,
                app: "smelt".to_string(),
                version: String::new(),
                pid,
                updated_at_ms: 0,
                state_since_ms: 0,
                report: StatusReport {
                    state: PublicState::Busy,
                    ..idle()
                },
            },
        )
        .unwrap();
    }

    #[test]
    fn status_path_uses_xdg_runtime_dir() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        assert_eq!(
            status_path_for_pid(7),
            dir.path().join("smelt/status/7.json")
        );
    }

    #[test]
    fn publisher_writes_and_reads_own_status() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let mut publisher = StatusPublisher::new().unwrap();
        publisher
            .publish(StatusReport {
                control: None,
                messages: false,
                attachable: false,
                ready: true,
                ending: false,
                window: None,
                activity: LiveActivity::default(),
                state: PublicState::NeedsAttention,
                reason: Some(PublicReason::TurnComplete),
                focused: false,
                running_procs: 2,
                running_agents: 1,
                workspace: PublicWorkspace {
                    cwd: "/repo/src".to_string(),
                    root: "/repo".to_string(),
                    project: "repo".to_string(),
                    branch: "main".to_string(),
                    worktree: String::new(),
                },
                session: PublicSession {
                    id: "session".to_string(),
                    title: Some("Fix login".to_string()),
                    slug: Some("fix-login".to_string()),
                    parent_id: None,
                    started_by: None,
                    headless: false,
                    peers: Vec::new(),
                    mode: Some("write".to_string()),
                    model: Some("anthropic/claude".to_string()),
                    resolved_model: Some("claude-opus-5-6".to_string()),
                    reasoning: Some("high".to_string()),
                    created_at_ms: 5,
                },
            })
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(publisher.path()).unwrap()).unwrap();
        assert_eq!(json["schema"], SCHEMA_VERSION);
        assert!(json.get("control").is_none());
        assert_eq!(json["state"], "needs_attention");
        assert_eq!(json["reason"], "turn_complete");
        assert_eq!(json["focused"], false);
        assert_eq!(json["running_procs"], 2);
        assert_eq!(json["running_agents"], 1);
        assert_eq!(
            json["workspace"],
            serde_json::json!({
                "cwd": "/repo/src",
                "root": "/repo",
                "project": "repo",
                "branch": "main",
            })
        );
        assert_eq!(
            json["session"],
            serde_json::json!({
                "id": "session",
                "title": "Fix login",
                "slug": "fix-login",
                "mode": "write",
                "model": "anthropic/claude",
                "resolved_model": "claude-opus-5-6",
                "reasoning": "high",
                "created_at_ms": 5,
            })
        );
        let status = read_status_for_pid(std::process::id()).unwrap();
        assert_eq!(status.report.state, PublicState::NeedsAttention);
        assert_eq!(status.report.session.slug.as_deref(), Some("fix-login"));

        publisher
            .publish(StatusReport {
                focused: true,
                workspace: PublicWorkspace {
                    cwd: "/other".to_string(),
                    ..PublicWorkspace::default()
                },
                ..idle()
            })
            .unwrap();
        let replaced = read_status_for_pid(std::process::id()).unwrap();
        assert_eq!(replaced.report.state, PublicState::Idle);
        assert!(replaced.report.focused);
        assert_eq!(replaced.report.workspace.cwd, "/other");
        assert_eq!(read_all_statuses().unwrap().sessions, vec![replaced]);

        drop(publisher);
        assert!(!status_path_for_pid(std::process::id()).exists());
        assert!(!lock_path_for_pid(std::process::id()).exists());
    }

    #[test]
    fn publisher_writes_only_when_status_changes() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let mut publisher = StatusPublisher::new().unwrap();
        let path = publisher.path().to_path_buf();
        publisher.publish(idle()).unwrap();
        fs::remove_file(&path).unwrap();

        publisher.publish(idle()).unwrap();
        assert!(!path.exists());

        publisher
            .publish(StatusReport {
                state: PublicState::Busy,
                ..idle()
            })
            .unwrap();
        assert_eq!(
            read_status_for_pid(std::process::id())
                .unwrap()
                .report
                .state,
            PublicState::Busy
        );
    }

    #[test]
    fn state_since_holds_until_the_state_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut publisher = StatusPublisher::new_in(dir.path(), 7).unwrap();
        let busy = StatusReport {
            state: PublicState::Busy,
            ..idle()
        };
        publisher.publish(busy.clone()).unwrap();
        publisher.last.as_mut().unwrap().state_since_ms = 1;
        let read = |path: &Path| {
            serde_json::from_str::<PublicStatus>(&fs::read_to_string(path).unwrap()).unwrap()
        };

        publisher
            .publish(StatusReport {
                running_procs: 1,
                ..busy
            })
            .unwrap();
        assert_eq!(read(publisher.path()).state_since_ms, 1);

        publisher.publish(idle()).unwrap();
        let status = read(publisher.path());
        assert_ne!(status.state_since_ms, 1);
        assert_eq!(status.state_since_ms, status.updated_at_ms);
    }

    #[test]
    fn status_is_live_exactly_while_its_lock_is_held() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let pid = 424_242;
        fs::create_dir_all(status_dir()).unwrap();
        write_record(pid);
        let lock = acquire_lifetime_lock(&lock_path_for_pid(pid)).unwrap();
        assert_eq!(
            read_status_for_pid(pid).unwrap().report.state,
            PublicState::Busy
        );

        // The OS releases the lock however the process ends, leaving its files.
        drop(lock);
        let err = read_status_for_pid(pid).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(read_all_statuses().unwrap(), Inventory::default());
        assert!(!status_path_for_pid(pid).exists());
        assert!(!lock_path_for_pid(pid).exists());
    }

    #[test]
    fn a_live_process_of_another_version_is_reported_by_version() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let pid = 424_244;
        fs::create_dir_all(status_dir()).unwrap();
        let _lock = acquire_lifetime_lock(&lock_path_for_pid(pid)).unwrap();
        // Development builds can change the format without a new schema.
        for schema in [SCHEMA_VERSION, SCHEMA_VERSION + 1] {
            let record = serde_json::json!({
                "schema": schema, "app": "smelt", "version": "9.0.0", "pid": pid,
                "session": {"id": "abc"}, "state": "new",
            });
            fs::write(status_path_for_pid(pid), record.to_string()).unwrap();
            let inventory = read_all_statuses().unwrap();
            assert!(inventory.sessions.is_empty());
            let other = Incompatible {
                pid,
                version: "9.0.0".into(),
                session: "abc".into(),
            };
            assert_eq!(inventory.incompatible, [other]);
            let err = read_status_for_pid(pid).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("smelt 9.0.0"), "{err}");
        }
    }

    #[test]
    fn second_publisher_for_a_pid_fails_instead_of_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let _first = StatusPublisher::new_in(dir.path(), 7).unwrap();
        let err = StatusPublisher::new_in(dir.path(), 7).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn publisher_starts_while_others_read_its_status() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let _ = read_status_for_pid(7);
                }
            });
            let started =
                (0..2_000).try_for_each(|_| StatusPublisher::new_in(dir.path(), 7).map(drop));
            done.store(true, Ordering::Relaxed);
            started.unwrap();
        });
    }

    #[test]
    fn read_all_removes_records_without_lock() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let pid = 424_243;
        write_record(pid);

        assert_eq!(read_all_statuses().unwrap(), Inventory::default());
        assert!(!status_path_for_pid(pid).exists());
    }
}
