//! The workspace: the files and processes a session works on.
//!
//! Tools and Lua share the same [`Workspace`]. [`LocalWorkspace`] operates
//! on the host. Permission policy and what the model has read stay with the
//! session, not the workspace.

mod local;
#[cfg(test)]
mod memory;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use local::probe_systemd_scope;
pub use local::LocalWorkspace;
#[cfg(test)]
pub(crate) use memory::MemoryWorkspace;

use crate::file_rules::RootedRules;
use futures_util::future::BoxFuture;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// The files and processes of a session.
pub trait Workspace: Send + Sync {
    /// What is at `path`, following symlinks.
    fn metadata(&self, path: &Path) -> io::Result<Metadata>;

    /// The bytes of the file at `path`, at most `max_bytes` of them.
    fn read(&self, path: &Path, max_bytes: Option<usize>) -> io::Result<FileRead>;

    /// Writes `contents` to the file at `path` when `condition` holds, and
    /// returns its new opaque revision, comparable only for equality. The parent
    /// directory must exist.
    fn write(
        &self,
        path: &Path,
        contents: &[u8],
        condition: WriteCondition,
    ) -> Result<u64, WriteError>;

    /// The entries of the directory at `path`, in no order.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>>;

    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Removes the file or symlink at `path`, or the directory: an empty one,
    /// or with all it holds when `recursive`.
    fn remove(&self, path: &Path, recursive: bool) -> io::Result<()>;

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Copies the file at `from` to `to`, and returns the bytes copied.
    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64>;

    /// The files under `dir` whose path relative to `dir` matches `pattern`,
    /// honoring `.gitignore` and `rules`, in no order.
    fn glob(
        &self,
        pattern: &str,
        dir: &Path,
        rules: &RootedRules,
        limits: GlobLimits,
    ) -> Result<GlobSearch, String>;

    /// Starts a process.
    fn spawn(&self, spec: ProcessSpec) -> BoxFuture<'_, io::Result<Box<dyn Process>>>;

    /// Start a task with an open stdin pipe. Unlike jobs, stdio servers
    /// must report startup errors to the caller without yielding.
    fn spawn_piped(&self, _spec: ProcessSpec) -> io::Result<(Box<dyn Process>, ProcessInput)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "workspace does not support piped processes",
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Other,
}

impl EntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub kind: EntryKind,
    pub len: u64,
    /// The modification time in Unix milliseconds.
    pub mtime_ms: u64,
    /// Workspace-local identity of this version. Not a timestamp.
    pub revision: u64,
}

/// A file as read: its first bytes, its size, and the version observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRead {
    pub bytes: Vec<u8>,
    /// The size of the whole file, which `bytes` may stop short of.
    pub len: u64,
    pub revision: u64,
}

impl FileRead {
    /// The bytes as text; an error for bytes that are not UTF-8.
    pub fn into_text(self) -> io::Result<String> {
        String::from_utf8(self.bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub path: PathBuf,
    pub kind: EntryKind,
}

/// When [`Workspace::write`] may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteCondition {
    Always,
    /// Only when nothing is at the path.
    Create,
    /// Only when the file still has the revision observed on read.
    Unchanged(u64),
}

#[derive(Debug)]
pub enum WriteError {
    /// Something is at the path, for [`WriteCondition::Create`].
    Exists,
    /// No file is at the path, for [`WriteCondition::Unchanged`].
    Missing,
    /// The file changed, for [`WriteCondition::Unchanged`].
    Changed,
    /// Another write to the file is under way.
    Busy,
    Io(io::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists => f.write_str("file already exists"),
            Self::Missing => f.write_str("file does not exist"),
            Self::Changed => f.write_str("file changed"),
            Self::Busy => {
                f.write_str("file is currently being edited by another agent, try again later")
            }
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<io::Error> for WriteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GlobLimits {
    /// Stop after this many matches.
    pub max: usize,
    /// Stop after looking at this many files.
    pub max_scanned: Option<usize>,
    pub timeout: Option<Duration>,
}

pub struct GlobMatch {
    pub mtime: SystemTime,
    pub path: String,
}

pub struct GlobSearch {
    pub matches: Vec<GlobMatch>,
    pub scanned: usize,
    pub match_limit_hit: bool,
    pub scan_limit_hit: bool,
    pub timed_out: bool,
}

/// What [`Workspace::spawn`] starts.
#[derive(Clone, Debug)]
pub struct ProcessSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Set on top of the inherited environment and non-interactive defaults
    /// such as `GIT_EDITOR=true`.
    pub env: HashMap<String, String>,
    /// Written to standard input, which then closes. `None` gives the
    /// process no input.
    pub stdin: Option<Vec<u8>>,
    /// The OS sandbox the process runs in; `None` runs it unconfined.
    pub sandbox: Option<smelt_sandbox::Policy>,
    pub kind: ProcessKind,
}

impl ProcessSpec {
    pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>, kind: ProcessKind) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: HashMap::new(),
            stdin: None,
            sandbox: None,
            kind,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessKind {
    /// A helper the caller waits on, such as a search. It ends when its
    /// [`Process`] drops.
    Task,
    /// A shell job. It runs in a scope of its own where the workspace has
    /// one, which bounds its memory and reports running out of it, and
    /// outlives its [`Process`].
    Job,
}

/// Input of a piped process. Dropping the writer closes stdin.
pub type ProcessInput = Pin<Box<dyn tokio::io::AsyncWrite + Send>>;

/// Output of a process, read as it comes.
pub type ProcessOutput = Pin<Box<dyn tokio::io::AsyncRead + Send>>;

/// A process a workspace started. It has no terminal; standard output and
/// error are pipes.
pub trait Process: Send {
    fn pid(&self) -> Option<u32>;

    /// Standard output; `None` once taken.
    fn take_stdout(&mut self) -> Option<ProcessOutput>;

    /// Standard error; `None` once taken.
    fn take_stderr(&mut self) -> Option<ProcessOutput>;

    /// Waits for the process to exit, and returns its exit code: `None`
    /// when a signal ended it.
    fn wait(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>>;

    /// Signal reported by the workspace after `wait`, when available.
    fn exit_signal(&self) -> Option<i32> {
        None
    }

    /// Ends the process and all it started.
    fn terminate(&mut self) -> BoxFuture<'_, ()>;

    /// Ends the process and all it started from anywhere, without waiting.
    fn terminator(&self) -> Terminator;

    /// After the process exits, waits for all it started to end too, and
    /// returns whether it ran out of memory. Dropping the wait loses
    /// nothing; wait again to go on.
    fn settle(&mut self) -> BoxFuture<'_, bool>;
}

/// Ends a process and all it started; see [`Process::terminator`].
#[derive(Clone)]
pub struct Terminator(Arc<dyn Fn() + Send + Sync>);

impl Terminator {
    pub fn new(terminate: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(terminate))
    }

    pub fn terminate(&self) {
        (self.0)();
    }
}

impl fmt::Debug for Terminator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Terminator")
    }
}
