//! [`LocalWorkspace`]: the files and processes of this machine.
//!
//! Shell jobs run in a systemd user scope where one is available, which
//! bounds their memory, reports running out of it, and ends everything they
//! start. Elsewhere they run as a process group.

use super::{
    DirEntry, EntryKind, FileRead, GlobLimits, GlobMatch, GlobSearch, Metadata, Process,
    ProcessInput, ProcessKind, ProcessOutput, ProcessSpec, Terminator, Workspace, WriteCondition,
    WriteError,
};
use crate::file_rules::RootedRules;
use futures_util::future::BoxFuture;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(any(target_os = "linux", all(test, unix)))]
use std::time::Duration;
use std::time::{Instant, UNIX_EPOCH};

const DEFAULT_NONINTERACTIVE_ENV: &[(&str, &str)] = &[
    ("GIT_EDITOR", "true"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("EDITOR", "true"),
    ("VISUAL", "true"),
];

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);

/// This machine. Clones share the probe of what it supports.
#[derive(Clone, Default)]
pub struct LocalWorkspace(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// Jobs run as process groups even where systemd scopes are available.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    process_groups_only: bool,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    memory_max_bytes: Option<u64>,
    #[cfg(target_os = "linux")]
    systemd_scope_available: tokio::sync::OnceCell<bool>,
}

impl LocalWorkspace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a checked file open for a local multi-file edit. The caller can
    /// validate every target before writing through these same handles.
    pub fn open_for_edit(path: &Path, expected: u64) -> Result<std::fs::File, WriteError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        check_write(&file, WriteCondition::Unchanged(expected))?;
        Ok(file)
    }

    /// A workspace whose jobs run as process groups only.
    #[cfg(test)]
    pub(crate) fn process_groups_only() -> Self {
        Self(Arc::new(Inner {
            process_groups_only: true,
            ..Inner::default()
        }))
    }

    /// A workspace whose jobs may use at most `max_bytes` of memory where
    /// they run in a scope.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_memory_limit(max_bytes: u64) -> Self {
        Self(Arc::new(Inner {
            memory_max_bytes: Some(max_bytes),
            ..Inner::default()
        }))
    }

    async fn systemd_scope_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            if self.0.process_groups_only {
                return false;
            }
            *self
                .0
                .systemd_scope_available
                .get_or_init(probe_systemd_scope)
                .await
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    async fn start(&self, spec: ProcessSpec) -> io::Result<LocalProcess> {
        let scope = match spec.kind {
            ProcessKind::Job if self.systemd_scope_available().await => {
                let sequence = NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed);
                Some(format!("smelt-job-{}-{sequence}.scope", std::process::id()))
            }
            _ => None,
        };
        let stdin = if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        self.launch(spec, scope, stdin)
    }

    fn launch(
        &self,
        spec: ProcessSpec,
        scope: Option<String>,
        stdin: Stdio,
    ) -> io::Result<LocalProcess> {
        let (program, mut args): (&str, Vec<std::ffi::OsString>) = match &scope {
            Some(unit) => {
                let mut args: Vec<std::ffi::OsString> = [
                    "--user",
                    "--scope",
                    "--quiet",
                    "--expand-environment=no",
                    "--unit",
                    unit,
                    "--property=OOMPolicy=kill",
                ]
                .map(Into::into)
                .into();
                if let Some(max_bytes) = self.0.memory_max_bytes {
                    // Keep the memory cap independent of the host's available swap.
                    args.push(format!("--property=MemoryMax={max_bytes}").into());
                    args.push("--property=MemorySwapMax=0".into());
                }
                args.push("--".into());
                args.push(spec.program.clone().into());
                ("systemd-run", args)
            }
            None => (&spec.program, Vec::new()),
        };
        args.extend(spec.args.iter().map(Into::into));
        // The sandbox wraps the outermost program; children inherit it.
        let mut command = match &spec.sandbox {
            Some(policy) => tokio::process::Command::from(smelt_sandbox::command(program, policy)?),
            None => tokio::process::Command::new(program),
        };
        command
            .args(args)
            .current_dir(&spec.cwd)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in DEFAULT_NONINTERACTIVE_ENV {
            command.env(key, value);
        }
        if spec.kind == ProcessKind::Job {
            // Never inherit an outer smelt instance's control identity.
            for key in protocol::event::CONTROL_ENV_KEYS {
                command.env_remove(key);
            }
        }
        command.envs(&spec.env);
        crate::process::without_controlling_terminal(command.as_std_mut());

        let mut wrapped = process_wrap::tokio::CommandWrap::from(command);
        #[cfg(windows)]
        {
            use process_wrap::tokio::{JobObject, KillOnDrop};
            wrapped.wrap(KillOnDrop).wrap(JobObject);
        }
        let mut child = wrapped.spawn()?;
        if let Some(input) = spec.stdin {
            let mut stdin = child.stdin().take().expect("stdin piped");
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(&input).await;
                // `stdin` drops here, closing the pipe so the child sees EOF.
            });
        }
        let stdout = child
            .stdout()
            .take()
            .map(|stdout| Box::pin(stdout) as ProcessOutput);
        let stderr = child
            .stderr()
            .take()
            .map(|stderr| Box::pin(stderr) as ProcessOutput);
        #[cfg(not(windows))]
        let process_group = child.id().and_then(|pid| i32::try_from(pid).ok());
        #[cfg(target_os = "linux")]
        let containment = match scope {
            Some(unit) => Containment::SystemdScope {
                unit,
                process_group,
            },
            None => Containment::ProcessGroup { process_group },
        };
        #[cfg(windows)]
        let containment = Containment::JobObject;
        #[cfg(all(not(target_os = "linux"), not(windows)))]
        let containment = Containment::ProcessGroup { process_group };
        Ok(LocalProcess {
            child,
            containment,
            kind: spec.kind,
            stdout,
            stderr,
            status: None,
            terminated: false,
            out_of_memory: false,
        })
    }
}

impl Workspace for LocalWorkspace {
    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        metadata_of(&std::fs::metadata(path)?)
    }

    fn read(&self, path: &Path, max_bytes: Option<usize>) -> io::Result<FileRead> {
        let mut file = std::fs::File::open(path)?;
        let metadata = metadata_of(&file.metadata()?)?;
        let mut bytes = Vec::new();
        match max_bytes {
            Some(max_bytes) => {
                Read::by_ref(&mut file)
                    .take(max_bytes as u64)
                    .read_to_end(&mut bytes)?;
            }
            None => {
                file.read_to_end(&mut bytes)?;
            }
        }
        Ok(FileRead {
            bytes,
            len: metadata.len,
            revision: metadata.revision,
        })
    }

    fn write(
        &self,
        path: &Path,
        contents: &[u8],
        condition: WriteCondition,
    ) -> Result<u64, WriteError> {
        if condition == WriteCondition::Create {
            return create(path, contents);
        }
        // Replace what a symlink points at, never the link.
        match path.canonicalize() {
            Ok(target) => replace(&target, contents, condition),
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            Err(_) if condition != WriteCondition::Always => Err(WriteError::Missing),
            // A dangling symlink: the file it names is the one to create.
            Err(_) if path.is_symlink() => {
                std::fs::write(path, contents)?;
                Ok(revision(&std::fs::metadata(path)?)?)
            }
            Err(_) => create(path, contents),
        }
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = match entry.file_type()? {
                file_type if file_type.is_dir() => EntryKind::Dir,
                file_type if file_type.is_file() => EntryKind::File,
                // Symlinks count as what they point to.
                _ => std::fs::metadata(entry.path())
                    .map_or(EntryKind::Other, |metadata| kind_of(&metadata)),
            };
            entries.push(DirEntry {
                path: entry.path(),
                kind,
            });
        }
        Ok(entries)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            std::fs::remove_file(path)
        } else if recursive {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_dir(path)
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        std::fs::copy(from, to)
    }

    fn glob(
        &self,
        pattern: &str,
        dir: &Path,
        rules: &RootedRules,
        limits: GlobLimits,
    ) -> Result<GlobSearch, String> {
        glob(pattern, dir, rules, limits)
    }

    fn spawn_piped(&self, spec: ProcessSpec) -> io::Result<(Box<dyn Process>, ProcessInput)> {
        if spec.kind != ProcessKind::Task || spec.stdin.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a piped task cannot be a job or have preset stdin",
            ));
        }
        let mut process = self.launch(spec, None, Stdio::piped())?;
        let stdin = process.child.stdin().take().expect("stdin piped");
        Ok((Box::new(process), Box::pin(stdin)))
    }

    fn spawn(&self, spec: ProcessSpec) -> BoxFuture<'_, io::Result<Box<dyn Process>>> {
        Box::pin(async move {
            self.start(spec)
                .await
                .map(|process| Box::new(process) as Box<dyn Process>)
        })
    }
}

fn kind_of(metadata: &std::fs::Metadata) -> EntryKind {
    if metadata.is_file() {
        EntryKind::File
    } else if metadata.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::Other
    }
}

fn metadata_of(metadata: &std::fs::Metadata) -> io::Result<Metadata> {
    Ok(Metadata {
        kind: kind_of(metadata),
        len: metadata.len(),
        mtime_ms: unix_ms(metadata.modified()?),
        revision: revision(metadata)?,
    })
}

/// Use the full timestamp resolution. On Unix also distinguish replaced
/// files and rewrites that preserve mtime. The token stays exact in Lua.
fn revision(metadata: &std::fs::Metadata) -> io::Result<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    (metadata.modified()?, metadata.len()).hash(&mut hash);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
            .hash(&mut hash);
    }
    Ok(hash.finish() & i64::MAX as u64)
}

fn unix_ms(time: std::time::SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Publish a new file at `path`, which must be free.
fn create(path: &Path, contents: &[u8]) -> Result<u64, WriteError> {
    let dir = parent_dir(path);
    let staged = smelt_paths::stage_write(dir, None, |file| file.write_all(contents))?;
    let file = staged
        .persist_noclobber(path)
        .map_err(|e| match e.error.kind() {
            io::ErrorKind::AlreadyExists => WriteError::Exists,
            _ => WriteError::Io(e.error),
        })?;
    published(&file, dir)
}

/// Replace the file at the canonical `path` atomically, so readers see the
/// old or the new content whole. A file that a replacement would detach from
/// its other names, owner or mount is rewritten in place instead.
fn replace(path: &Path, contents: &[u8], condition: WriteCondition) -> Result<u64, WriteError> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file").into());
    }
    let mut original = std::fs::OpenOptions::new().write(true).open(path)?;
    let meta = check_write(&original, condition)?;
    let dir = parent_dir(path);
    let staged = if has_other_names(&meta) {
        None
    } else {
        match smelt_paths::stage_write(dir, Some(meta.permissions()), |file| {
            file.write_all(contents)
        }) {
            Ok(staged) => Some(staged).filter(|staged| same_owner(staged.as_file(), &meta)),
            // The directory takes no new files, though this one is writable.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                None
            }
            Err(e) => return Err(e.into()),
        }
    };
    if revision(&std::fs::metadata(path)?)? != revision(&meta)? {
        return Err(WriteError::Changed);
    }
    if let Some(staged) = staged {
        // Keep both inodes locked across publication. A waiter may have opened
        // the old inode before a prior save replaced the directory entry.
        #[cfg(unix)]
        lock(staged.as_file())?;
        match staged.persist(path) {
            Ok(file) => return published(&file, dir),
            // A mount point, such as a file bound into a container.
            Err(e)
                if matches!(
                    e.error.kind(),
                    io::ErrorKind::ResourceBusy | io::ErrorKind::CrossesDevices
                ) => {}
            Err(e) => return Err(e.error.into()),
        }
    }
    original.set_len(0)?;
    original.write_all(contents)?;
    original.sync_all()?;
    Ok(revision(&original.metadata()?)?)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The revision of `file` once its directory entry is durable.
fn published(file: &std::fs::File, dir: &Path) -> Result<u64, WriteError> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(revision(&file.metadata()?)?)
}

#[cfg(unix)]
fn has_other_names(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) > 1
}

#[cfg(not(unix))]
fn has_other_names(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn same_owner(staged: &std::fs::File, original: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    staged
        .metadata()
        .is_ok_and(|meta| (meta.uid(), meta.gid()) == (original.uid(), original.gid()))
}

#[cfg(not(unix))]
fn same_owner(_: &std::fs::File, _: &std::fs::Metadata) -> bool {
    true
}

fn check_write(
    file: &std::fs::File,
    condition: WriteCondition,
) -> Result<std::fs::Metadata, WriteError> {
    #[cfg(unix)]
    lock(file)?;
    let meta = file.metadata()?;
    if let WriteCondition::Unchanged(expected) = condition {
        if revision(&meta)? != expected {
            return Err(WriteError::Changed);
        }
    }
    Ok(meta)
}

/// Advisory locks are released with the file handle.
#[cfg(unix)]
fn lock(file: &std::fs::File) -> Result<(), WriteError> {
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => WriteError::Busy,
        std::fs::TryLockError::Error(error) => WriteError::Io(error),
    })
}

// ── Glob ──────────────────────────────────────────────────────────────────

/// Walks the narrowest literal subtree `pattern` implies, honoring
/// `.gitignore` and `rules`, and matches paths relative to `dir`.
fn glob(
    pattern: &str,
    dir: &Path,
    rules: &RootedRules,
    limits: GlobLimits,
) -> Result<GlobSearch, String> {
    let matcher = match globset::Glob::new(pattern) {
        Ok(glob) => glob.compile_matcher(),
        Err(error) => return Err(format!("invalid glob pattern: {error}")),
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let deadline = limits.timeout.map(|timeout| Instant::now() + timeout);
    let scan_limit = limits.max_scanned.unwrap_or(usize::MAX);
    let empty = |scanned, match_limit_hit| GlobSearch {
        matches: Vec::new(),
        scanned,
        match_limit_hit,
        scan_limit_hit: false,
        timed_out: false,
    };

    if limits.max == 0 {
        return Ok(empty(0, true));
    }

    if !has_glob_meta(pattern) {
        let path = dir.join(pattern);
        if !path.is_file() || !matcher.is_match(Path::new(pattern)) {
            return Ok(empty(1, false));
        }
        let mtime = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map_err(|error| error.to_string())?;
        return Ok(GlobSearch {
            matches: vec![GlobMatch {
                mtime,
                path: path.display().to_string(),
            }],
            ..empty(1, false)
        });
    }

    let walk_root = match literal_prefix_before_meta(pattern) {
        Some(prefix) => dir.join(prefix),
        None => dir.to_path_buf(),
    };
    if !walk_root.exists() {
        return Ok(empty(0, false));
    }

    let rules = rules.starting_at(&walk_root);
    let walker = ignore::WalkBuilder::new(&walk_root)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            rules.admits(entry.path(), is_dir)
        })
        .build();

    let mut search = empty(0, false);
    for entry in walker {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            search.timed_out = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if search.scanned >= scan_limit {
            search.scan_limit_hit = true;
            break;
        }
        search.scanned += 1;
        let path = entry.path();
        let relative = path.strip_prefix(dir).unwrap_or(path);
        if !matcher.is_match(relative) {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        if let Some(mtime) = mtime {
            search.matches.push(GlobMatch {
                mtime,
                path: path.display().to_string(),
            });
        }
        if search.matches.len() >= limits.max {
            search.match_limit_hit = true;
            break;
        }
    }
    Ok(search)
}

fn has_glob_meta(pattern: &str) -> bool {
    pattern
        .chars()
        .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
}

fn literal_prefix_before_meta(pattern: &str) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    for segment in pattern.split('/') {
        if segment.is_empty() {
            continue;
        }
        if has_glob_meta(segment) {
            break;
        }
        prefix.push(segment);
    }
    (!prefix.as_os_str().is_empty()).then_some(prefix)
}

// ── Processes ─────────────────────────────────────────────────────────────

struct LocalProcess {
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
    containment: Containment,
    kind: ProcessKind,
    stdout: Option<ProcessOutput>,
    stderr: Option<ProcessOutput>,
    status: Option<std::process::ExitStatus>,
    terminated: bool,
    out_of_memory: bool,
}

impl Process for LocalProcess {
    fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    fn take_stdout(&mut self) -> Option<ProcessOutput> {
        self.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<ProcessOutput> {
        self.stderr.take()
    }

    fn wait(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>> {
        Box::pin(async move {
            let status = self.child.wait().await?;
            self.status = Some(status);
            Ok(status.code())
        })
    }

    #[cfg(unix)]
    fn exit_signal(&self) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        self.status?.signal()
    }

    fn terminate(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.terminated = true;
            match self.kind {
                // A helper gets to clean up after itself.
                ProcessKind::Task => self.containment.interrupt(self.child.as_mut()),
                ProcessKind::Job => self.containment.terminate(self.child.as_mut()).await,
            }
        })
    }

    fn terminator(&self) -> Terminator {
        let containment = self.containment.clone();
        Terminator::new(move || containment.terminate_detached())
    }

    fn settle(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if let Containment::SystemdScope { unit, .. } = &self.containment {
                let unit = unit.clone();
                let mut status_failures = 0;
                loop {
                    match systemd_scope_status(&unit).await {
                        Ok(status) => {
                            status_failures = 0;
                            self.out_of_memory |= status.out_of_memory;
                            if !status.active {
                                if self.out_of_memory {
                                    reset_failed_scope(&unit).await;
                                }
                                return self.out_of_memory;
                            }
                        }
                        Err(_) => {
                            status_failures += 1;
                            if status_failures >= 20 {
                                self.terminate().await;
                                return self.out_of_memory;
                            }
                        }
                    }
                    if self.terminated {
                        stop_systemd_scope(&unit).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            self.out_of_memory
        })
    }
}

impl Drop for LocalProcess {
    fn drop(&mut self) {
        if self.kind == ProcessKind::Task && self.status.is_none() {
            self.containment.terminate_detached();
            let _ = self.child.start_kill();
        }
    }
}

#[derive(Clone, Debug)]
enum Containment {
    #[cfg(target_os = "linux")]
    SystemdScope {
        unit: String,
        process_group: Option<i32>,
    },
    #[cfg(not(windows))]
    ProcessGroup { process_group: Option<i32> },
    #[cfg(windows)]
    JobObject,
}

impl Containment {
    async fn terminate(&self, child: &mut dyn process_wrap::tokio::ChildWrapper) {
        match self {
            #[cfg(target_os = "linux")]
            Self::SystemdScope {
                unit,
                process_group,
            } => {
                kill_process_group(*process_group);
                let _ = child.start_kill();
                stop_systemd_scope(unit).await;
            }
            #[cfg(not(windows))]
            Self::ProcessGroup { process_group } => {
                kill_process_group(*process_group);
                let _ = child.start_kill();
            }
            #[cfg(windows)]
            Self::JobObject => {
                let _ = child.start_kill();
            }
        }
    }

    /// Asks the process and all it started to end.
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn interrupt(&self, child: &mut dyn process_wrap::tokio::ChildWrapper) {
        match self {
            #[cfg(target_os = "linux")]
            Self::SystemdScope { process_group, .. } => {
                signal_process_group(*process_group, libc::SIGTERM)
            }
            #[cfg(not(windows))]
            Self::ProcessGroup { process_group } => {
                signal_process_group(*process_group, libc::SIGTERM)
            }
            #[cfg(windows)]
            Self::JobObject => {
                let _ = child.start_kill();
            }
        }
    }

    fn terminate_detached(&self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::SystemdScope {
                unit,
                process_group,
            } => {
                kill_process_group(*process_group);
                let unit = unit.clone();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move { stop_systemd_scope(&unit).await });
                }
            }
            #[cfg(not(windows))]
            Self::ProcessGroup { process_group } => kill_process_group(*process_group),
            #[cfg(windows)]
            Self::JobObject => {}
        }
    }
}

#[cfg(unix)]
fn signal_process_group(process_group: Option<i32>, signal: i32) {
    if let Some(process_group) = process_group {
        // SAFETY: the process starts as a session leader, so this negative
        // pid targets only its process group.
        unsafe {
            libc::kill(-process_group, signal);
        }
    }
}

#[cfg(unix)]
fn kill_process_group(process_group: Option<i32>) {
    signal_process_group(process_group, libc::SIGKILL);
}

#[cfg(all(not(unix), not(windows)))]
fn signal_process_group(_process_group: Option<i32>, _signal: i32) {}

#[cfg(all(not(unix), not(windows)))]
fn kill_process_group(_process_group: Option<i32>) {}

#[cfg(target_os = "linux")]
const SYSTEMD_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "linux")]
async fn run_status_with_timeout(
    mut command: tokio::process::Command,
    timeout: Duration,
) -> io::Result<std::process::ExitStatus> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    tokio::time::timeout(timeout, child.wait())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "systemd command timed out"))?
}

#[cfg(target_os = "linux")]
async fn run_systemd_status(
    command: tokio::process::Command,
) -> io::Result<std::process::ExitStatus> {
    run_status_with_timeout(command, SYSTEMD_COMMAND_TIMEOUT).await
}

#[cfg(target_os = "linux")]
async fn run_systemd_output(
    mut command: tokio::process::Command,
) -> io::Result<std::process::Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn()?;
    tokio::time::timeout(SYSTEMD_COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "systemd command timed out"))?
}

#[cfg(target_os = "linux")]
pub(crate) async fn probe_systemd_scope() -> bool {
    let sequence = NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed);
    let unit = format!("smelt-job-probe-{}-{sequence}.scope", std::process::id());
    let mut command = tokio::process::Command::new("systemd-run");
    command.args([
        "--user",
        "--scope",
        "--quiet",
        "--expand-environment=no",
        "--unit",
        &unit,
        "--property=OOMPolicy=kill",
        "--",
        "true",
    ]);
    run_systemd_status(command)
        .await
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
async fn stop_systemd_scope(unit: &str) {
    let mut kill = tokio::process::Command::new("systemctl");
    kill.args([
        "--user",
        "kill",
        "--kill-whom=all",
        "--signal=SIGKILL",
        unit,
    ]);
    let _ = run_systemd_status(kill).await;
    // A scope registration can outlive a wrapper killed during startup.
    // Killing members alone does not retire that empty scope.
    let mut stop = tokio::process::Command::new("systemctl");
    stop.args(["--user", "stop", "--no-block", unit]);
    let _ = run_systemd_status(stop).await;
}

#[cfg(target_os = "linux")]
struct SystemdScopeStatus {
    active: bool,
    out_of_memory: bool,
}

#[cfg(target_os = "linux")]
async fn systemd_scope_status(unit: &str) -> io::Result<SystemdScopeStatus> {
    let mut command = tokio::process::Command::new("systemctl");
    command.args([
        "--user",
        "show",
        unit,
        "--property=LoadState",
        "--property=ActiveState",
        "--property=Result",
    ]);
    let output = run_systemd_output(command).await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "systemctl failed with status {}",
            output.status
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let property = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    let load_state =
        property("LoadState").ok_or_else(|| io::Error::other("systemctl omitted LoadState"))?;
    let active_state =
        property("ActiveState").ok_or_else(|| io::Error::other("systemctl omitted ActiveState"))?;
    Ok(SystemdScopeStatus {
        active: load_state != "not-found"
            && matches!(active_state, "active" | "activating" | "deactivating"),
        out_of_memory: property("Result").unwrap_or_default() == "oom-kill",
    })
}

#[cfg(target_os = "linux")]
async fn reset_failed_scope(unit: &str) {
    let mut command = tokio::process::Command::new("systemctl");
    command.args(["--user", "reset-failed", unit]);
    let _ = run_systemd_status(command).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn limits(max_scanned: Option<usize>) -> GlobLimits {
        GlobLimits {
            max: 200,
            max_scanned,
            timeout: None,
        }
    }

    #[test]
    fn literal_prefix_uses_existing_subtree() {
        assert_eq!(
            literal_prefix_before_meta("crates/smelt_term/**/*.rs"),
            Some(PathBuf::from("crates/smelt_term"))
        );
        assert_eq!(
            literal_prefix_before_meta("crates/term/src/*.rs"),
            Some(PathBuf::from("crates/term/src"))
        );
        assert_eq!(literal_prefix_before_meta("**/*.rs"), None);
        assert_eq!(literal_prefix_before_meta("*.rs"), None);
    }

    #[test]
    fn glob_returns_empty_for_missing_literal_prefix() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("present/src")).unwrap();
        std::fs::write(tmp.path().join("present/src/lib.rs"), "fn main() {}").unwrap();

        let search = glob(
            "missing/**/*.rs",
            tmp.path(),
            &RootedRules::default(),
            limits(None),
        )
        .unwrap();
        assert!(search.matches.is_empty());
    }

    #[test]
    fn glob_matches_inside_literal_prefix() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("crates/term/src")).unwrap();
        std::fs::write(tmp.path().join("crates/term/src/lib.rs"), "pub mod x;").unwrap();
        std::fs::write(tmp.path().join("crates/term/src/lib.txt"), "nope").unwrap();

        let matches = glob(
            "crates/term/**/*.rs",
            tmp.path(),
            &RootedRules::default(),
            limits(None),
        )
        .unwrap()
        .matches;
        assert_eq!(matches.len(), 1);
        assert!(Path::new(&matches[0].path).ends_with(Path::new("crates/term/src/lib.rs")));
    }

    #[test]
    fn glob_stops_after_scan_cap() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.txt"), "a").unwrap();
        std::fs::write(tmp.path().join("src/b.txt"), "b").unwrap();

        let result = glob(
            "**/*.missing",
            tmp.path(),
            &RootedRules::default(),
            limits(Some(1)),
        )
        .unwrap();
        assert!(result.matches.is_empty());
        assert!(result.scan_limit_hit);
        assert!(!result.match_limit_hit);
        assert_eq!(result.scanned, 1);
    }

    #[test]
    fn glob_matches_exact_literal_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "pub mod x;").unwrap();

        let matches = glob(
            "src/lib.rs",
            tmp.path(),
            &RootedRules::default(),
            limits(None),
        )
        .unwrap()
        .matches;
        assert_eq!(matches.len(), 1);
        assert!(Path::new(&matches[0].path).ends_with(Path::new("src/lib.rs")));
    }

    #[test]
    fn writes_check_their_condition() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("a.txt");
        let workspace = LocalWorkspace::new();

        let created = workspace
            .write(&path, b"one", WriteCondition::Create)
            .unwrap();
        assert!(matches!(
            workspace.write(&path, b"two", WriteCondition::Create),
            Err(WriteError::Exists)
        ));
        assert!(matches!(
            workspace.write(&path, b"two", WriteCondition::Unchanged(created + 1)),
            Err(WriteError::Changed)
        ));
        workspace
            .write(&path, b"two", WriteCondition::Unchanged(created))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert!(matches!(
            workspace.write(
                &tmp.path().join("missing.txt"),
                b"x",
                WriteCondition::Unchanged(created)
            ),
            Err(WriteError::Missing)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_with_the_same_size_and_timestamp_invalidates_reads() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("file");
        let replacement = tmp.path().join("other");
        let workspace = LocalWorkspace::new();
        std::fs::write(&path, b"old").unwrap();
        let observed = workspace.read(&path, None).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&replacement, b"new").unwrap();
        std::fs::File::open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(matches!(
            workspace.write(&path, b"lost", WriteCondition::Unchanged(observed.revision)),
            Err(WriteError::Changed)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn replace_preserves_symlink_and_permissions_and_leaves_old_readers_intact() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("file");
        let link = tmp.path().join("link");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        symlink("file", &link).unwrap();
        let mut reader = std::fs::File::open(&path).unwrap();
        let ws = LocalWorkspace::new();
        let before = ws.metadata(&link).unwrap().revision;
        let after = ws
            .write(&link, b"new", WriteCondition::Unchanged(before))
            .unwrap();
        assert!(link.is_symlink());
        assert_eq!(ws.metadata(&path).unwrap().revision, after);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o750);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
    }

    #[cfg(unix)]
    #[test]
    fn writes_reach_every_hard_link_and_through_a_dangling_symlink() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("file");
        let alias = tmp.path().join("alias");
        let ws = LocalWorkspace::new();
        std::fs::write(&path, b"old text").unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        let before = ws.metadata(&path).unwrap().revision;
        let after = ws
            .write(&path, b"new", WriteCondition::Unchanged(before))
            .unwrap();
        assert_eq!(std::fs::read(&alias).unwrap(), b"new");
        assert_eq!(ws.metadata(&path).unwrap().revision, after);

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("target", &link).unwrap();
        ws.write(&link, b"made", WriteCondition::Always).unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(tmp.path().join("target")).unwrap(), b"made");
    }

    #[cfg(unix)]
    #[test]
    fn a_writable_file_saves_in_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("dir");
        let path = dir.join("file");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&path, b"old text").unwrap();
        let mode = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode));
        mode(0o555).unwrap();
        let written = LocalWorkspace::new().write(&path, b"new", WriteCondition::Always);
        mode(0o755).unwrap();
        written.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn a_locked_file_is_busy() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("owned.txt");
        let workspace = LocalWorkspace::new();
        let mtime = workspace
            .write(&path, b"old", WriteCondition::Always)
            .unwrap();
        let owner = std::fs::File::open(&path).unwrap();
        lock(&owner).unwrap();

        for condition in [WriteCondition::Always, WriteCondition::Unchanged(mtime)] {
            assert!(matches!(
                workspace.write(&path, b"new", condition),
                Err(WriteError::Busy)
            ));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        drop(owner);
        workspace
            .write(&path, b"new", WriteCondition::Unchanged(mtime))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn reads_stop_at_the_limit_and_report_the_whole_size() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("a.txt");
        std::fs::write(&path, "abcdef").unwrap();

        let read = LocalWorkspace::new().read(&path, Some(2)).unwrap();
        assert_eq!(read.bytes, b"ab");
        assert_eq!(read.len, 6);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_task_ends_with_what_it_started() {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("child.pid");
        let mut spec = ProcessSpec::new("sh", tmp.path(), ProcessKind::Task);
        spec.args = vec![
            "-c".into(),
            format!("sleep 30 & echo $! > {}; wait", pid_file.display()),
        ];
        let process = LocalWorkspace::new().spawn(spec).await.unwrap();
        let pid = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse::<i32>().ok())
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        drop(process);

        tokio::time::timeout(Duration::from_secs(2), async {
            // SAFETY: signal 0 only checks that the process exists.
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the grandchild outlived its task");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn systemd_control_timeout_kills_and_reaps_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("systemd-command.pid");
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(format!("echo $$ > '{}'; sleep 30", pid_file.display()));

        let error = run_status_with_timeout(command, Duration::from_millis(100))
            .await
            .unwrap_err();
        let pid = std::fs::read_to_string(pid_file)
            .expect("timed command wrote pid")
            .trim()
            .parse::<i32>()
            .unwrap();

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        tokio::time::timeout(Duration::from_secs(2), async {
            // SAFETY: signal 0 only checks that the process exists.
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the timed command outlived its timeout");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn terminating_a_job_during_startup_retires_its_scope() {
        if !probe_systemd_scope().await {
            return;
        }
        let workspace = LocalWorkspace::new();
        for _ in 0..4 {
            let mut spec = ProcessSpec::new("sh", std::env::temp_dir(), ProcessKind::Job);
            spec.args = vec!["-c".into(), "sleep 30".into()];
            let mut process = workspace.start(spec).await.unwrap();
            let Containment::SystemdScope { unit, .. } = process.containment.clone() else {
                panic!("expected systemd containment");
            };
            process.terminator().terminate();
            tokio::time::timeout(Duration::from_secs(5), async {
                process.wait().await.unwrap();
                process.terminate().await;
                process.settle().await
            })
            .await
            .unwrap();
            assert!(!systemd_scope_status(&unit).await.unwrap().active);
        }
    }
}
