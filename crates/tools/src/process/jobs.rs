//! Shell jobs: [`JobSupervisor`] owns every one from spawn through completion,
//! including bounded output, following, detaching, cancellation, and completion
//! notification. The workspace contains the job.

use super::LossyLines;
use crate::output_limit::{limit_text_tail_with_max_bytes, OutputLimiter, DEFAULT_MAX_BYTES};
use crate::workspace::{Process, ProcessKind, ProcessOutput, ProcessSpec, Terminator, Workspace};
use protocol::JobTermination;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::BufReader;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

static NEXT_FOLLOWER_ID: AtomicU64 = AtomicU64::new(1);

const MAX_RUNNING_JOBS: usize = 64;
const MAX_COMPLETED_JOBS: usize = 64;
const MAX_COMPLETED_JOB_BYTES: usize = 8 * 1024 * 1024;

/// The last line of a live preview the job stopped forwarding; the job's final
/// bounded output replaces the preview when it finishes.
pub const LIVE_OUTPUT_TRUNCATION_NOTICE: &str =
    "[live process output truncated; final bounded output will replace this preview]";

#[derive(Debug, Clone)]
pub struct JobRunOutput {
    /// Bounded stdout and stderr interleaved in arrival order.
    pub content: String,
    pub is_error: bool,
    pub timed_out: bool,
    pub background_id: Option<String>,
    pub exit_code: Option<i32>,
    pub termination: Option<JobTermination>,
}

impl JobRunOutput {
    fn failed(content: String) -> Self {
        Self {
            content,
            is_error: true,
            timed_out: false,
            background_id: None,
            exit_code: None,
            termination: None,
        }
    }

    fn stopped(content: String) -> Self {
        Self {
            termination: Some(JobTermination::Stopped),
            ..Self::failed(content)
        }
    }

    /// The job `id` goes on without the call.
    fn backgrounded(content: String, id: String) -> Self {
        Self {
            is_error: false,
            background_id: Some(id),
            ..Self::failed(content)
        }
    }
}

impl From<JobOutput> for JobRunOutput {
    fn from(output: JobOutput) -> Self {
        let termination = output.termination.unwrap_or(JobTermination::Signaled);
        let mut content = output.text;
        if termination == JobTermination::OutOfMemory {
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str("command was terminated after an out-of-memory event");
        }
        Self {
            content,
            is_error: termination != JobTermination::Exited || output.exit_code != Some(0),
            timed_out: false,
            background_id: None,
            exit_code: output.exit_code,
            termination: Some(termination),
        }
    }
}

pub struct JobRunConfig {
    /// What the command does, in the words of its caller.
    pub description: Option<String>,
    pub timeout: Option<Duration>,
    pub shell: ShellSpec,
    pub cwd: PathBuf,
    pub started_at: Instant,
    pub cancel: Option<CancellationToken>,
    pub background_on_timeout: bool,
    /// The tool call that waits for the command and can leave it running in the
    /// background.
    pub waiting_call: Option<String>,
}

/// Shell used to run a string-form command (`sh -c <cmd>` by default).
/// Pass `Some(("/bin/zsh", &["-fc"]))` to swap the shell wholesale.
#[derive(Clone, Debug)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    /// The OS sandbox the command runs in; `None` runs it unconfined.
    pub sandbox: Option<smelt_sandbox::Policy>,
    /// Kept for as long as the command runs.
    pub lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl Default for ShellSpec {
    fn default() -> Self {
        Self {
            program: "sh".into(),
            args: vec!["-c".into()],
            env: HashMap::new(),
            sandbox: None,
            lease: None,
        }
    }
}

/// An ID no other job has, not even one of an earlier process, which a saved
/// session may still name.
fn new_job_id() -> String {
    let suffix: String = std::iter::repeat_with(|| fastrand::char('0'..='z'))
        .filter(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        .take(6)
        .collect();
    format!("proc_{suffix}")
}

struct ForegroundFollower {
    order: u64,
    detach_tx: Option<watch::Sender<bool>>,
}

enum NotificationState {
    Pending,
    Delivered,
    Suppressed,
    Sent,
    /// Nobody waits for the completion anymore, though it may still be on
    /// its way.
    Dismissed,
}

enum JobVisibility {
    Foreground {
        follower: Option<ForegroundFollower>,
    },
    Background {
        notification: NotificationState,
    },
    RemoveOnFinish,
}

/// How a job starts.
enum JobStart {
    /// A caller waits for the job. A tool call that can leave it running
    /// names itself.
    Foreground { waiting_call: Option<String> },
    /// Nobody waits. `notify` delivers the completion to the job's owner.
    Background { notify: bool },
    /// An unattended job of the process this one took over from.
    Again {
        id: String,
        output_path: Option<PathBuf>,
    },
}

/// A running job that reports to nobody, such as a server, with what it takes
/// to run it again in the process that takes over the session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnattendedJob {
    pub id: String,
    pub command: String,
    pub description: Option<String>,
    pub cwd: PathBuf,
    pub sandbox: Option<smelt_sandbox::Policy>,
    pub output_path: Option<PathBuf>,
}

enum JobLifecycle {
    Running {
        stop_tx: Option<mpsc::Sender<()>>,
    },
    Finished {
        exit_code: Option<i32>,
        termination: JobTermination,
        finished_at: Instant,
    },
}

struct Job {
    pid: Option<u32>,
    output: OutputLimiter,
    log: Option<Arc<OutputLog>>,
    lifecycle: JobLifecycle,
    visibility: JobVisibility,
    waiting_call: Option<String>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    /// How to run the job again, if it is unattended.
    unattended: Option<UnattendedJob>,
    started_at: Instant,
    /// The wall time of `started_at`, in Unix milliseconds.
    started_at_ms: u64,
    /// The session position when the job started. See
    /// [`JobSupervisor::set_position`].
    position: usize,
    finished_rx: watch::Receiver<Option<JobOutput>>,
    /// How many lines the job printed, for those that follow it.
    printed: watch::Sender<usize>,
    terminator: Terminator,
}

/// Reads what a job prints. See [`JobSupervisor::follow`].
pub struct OutputFollower {
    supervisor: JobSupervisor,
    id: String,
    read: usize,
    printed: watch::Receiver<usize>,
    finished: watch::Receiver<Option<JobOutput>>,
}

impl OutputFollower {
    /// Waits for lines the job printed since the last call. A reader that falls
    /// behind the retained output misses the lines in between. `None` once the
    /// job ended and all was read.
    pub async fn next_lines(&mut self) -> Option<Vec<String>> {
        loop {
            // Checked first, so nothing is printed after the last read.
            let finished = self.finished.borrow().is_some();
            let lines = {
                let jobs = self.supervisor.0.jobs.lock().unwrap();
                jobs.get(&self.id).map(|job| {
                    let lines = job.output.lines_after(self.read);
                    self.read = job.output.total_lines();
                    lines
                })
            };
            if let Some(lines) = lines.filter(|lines| !lines.is_empty()) {
                return Some(lines);
            }
            if finished {
                return None;
            }
            tokio::select! {
                Ok(()) = self.printed.changed() => {}
                ended = self.finished.changed() => ended.ok()?,
            }
        }
    }

    /// How the job ended, with its exit code. `None` while it runs.
    pub fn end(&self) -> Option<(JobTermination, Option<i32>)> {
        let output = self.finished.borrow();
        let output = output.as_ref()?;
        Some((output.termination?, output.exit_code))
    }
}

enum StopDisposition {
    AwaitFinish,
    RemoveOnFinish,
}

struct JobStopRequest {
    stop_tx: Option<mpsc::Sender<()>>,
    finished_rx: watch::Receiver<Option<JobOutput>>,
    terminator: Terminator,
    restore_notification: bool,
}

impl JobStopRequest {
    fn signal(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.try_send(());
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobCompletion {
    pub id: String,
    /// See [`protocol::process_name`].
    pub name: Option<String>,
    pub exit_code: Option<i32>,
    pub termination: JobTermination,
    /// Bounded stdout and stderr captured before the completed job can be pruned.
    pub output: String,
}

struct JobSupervisorInner {
    jobs: Mutex<HashMap<String, Job>>,
    saved_outputs: Mutex<VecDeque<Arc<OutputLog>>>,
    completion_tx: Mutex<Option<mpsc::UnboundedSender<JobCompletion>>>,
    pending_completions: Mutex<HashSet<String>>,
    position: AtomicUsize,
    running_slots: Arc<tokio::sync::Semaphore>,
    workspace: Arc<dyn Workspace>,
}

pub struct JobInfo {
    pub id: String,
    pub pid: Option<u32>,
    pub command: String,
    /// What the command does, in the words of its caller.
    pub description: Option<String>,
    /// Where the command started, when known.
    pub cwd: Option<PathBuf>,
    /// Unix milliseconds.
    pub started_at_ms: u64,
    pub elapsed_ms: u64,
    pub running: bool,
    /// Whether the agent still gets the result.
    pub awaited: bool,
    pub exit_code: Option<i32>,
    pub termination: Option<JobTermination>,
}

#[derive(Clone, Debug)]
pub struct JobOutput {
    pub text: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub termination: Option<JobTermination>,
    pub elapsed_ms: u64,
    pub pid: Option<u32>,
}

impl JobOutput {
    /// The output followed by how the job ended, once it has.
    pub fn with_ending(self) -> String {
        if self.running {
            return self.text;
        }
        with_ending(self.text, self.termination, self.exit_code)
    }
}

/// The output of a finished process followed by how it ended, as the model
/// reads it.
pub fn with_ending(
    text: String,
    termination: Option<JobTermination>,
    exit_code: Option<i32>,
) -> String {
    let ending = match (termination, exit_code) {
        (Some(JobTermination::OutOfMemory), _) => {
            "process was terminated after an out-of-memory event".to_string()
        }
        (Some(JobTermination::Stopped), _) => "process was stopped".to_string(),
        (Some(JobTermination::Signaled), _) => "process was terminated by a signal".to_string(),
        (_, Some(code)) => format!("process exited with code {code}"),
        (_, None) => "process exited".to_string(),
    };
    if text.is_empty() {
        ending
    } else {
        format!("{text}\n\n{ending}")
    }
}

pub(crate) struct OutputLog {
    path: tempfile::TempPath,
    final_published: Mutex<bool>,
}

impl OutputLog {
    fn new() -> io::Result<Arc<Self>> {
        Self::create(None)
    }

    /// An empty log at `path`, where an earlier process kept one.
    fn at(path: &Path) -> io::Result<Arc<Self>> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?;
        Ok(Arc::new(Self {
            path: tempfile::TempPath::try_from_path(path)?,
            final_published: Mutex::new(false),
        }))
    }

    fn create(contents: Option<&str>) -> io::Result<Arc<Self>> {
        use std::io::Write;
        let mut file = tempfile::Builder::new()
            .prefix("smelt-")
            .suffix(".log")
            .tempfile()?;
        if let Some(text) = contents {
            file.write_all(text.as_bytes())?;
        }
        Ok(Arc::new(Self {
            path: file.into_temp_path(),
            final_published: Mutex::new(contents.is_some()),
        }))
    }

    pub(crate) fn finished_path(&self) -> Option<&Path> {
        (*self.final_published.lock().unwrap()).then_some(&self.path)
    }

    // Readers need atomic replacement, not durable fsyncs for a temporary log.
    fn publish(&self, supervisor: &JobSupervisorInner, id: &str) -> io::Result<()> {
        use std::io::Write;
        // Detaching and exiting may race. Serialize before taking the snapshot
        // so an older write cannot overwrite the exit status.
        let mut final_published = self.final_published.lock().unwrap();
        if *final_published {
            return Ok(());
        }
        let snapshot = supervisor
            .jobs
            .lock()
            .unwrap()
            .get(id)
            .map(Job::snapshot_output);
        let Some(output) = snapshot else {
            return Ok(());
        };
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        let finished = !output.running;
        writeln!(file, "{}", output.with_ending())?;
        file.persist(&*self.path)?;
        *final_published = finished;
        Ok(())
    }
}

impl Job {
    fn is_finished(&self) -> bool {
        matches!(self.lifecycle, JobLifecycle::Finished { .. })
    }

    fn elapsed_ms(&self) -> u64 {
        let finished_at = match self.lifecycle {
            JobLifecycle::Running { .. } => Instant::now(),
            JobLifecycle::Finished { finished_at, .. } => finished_at,
        };
        finished_at
            .saturating_duration_since(self.started_at)
            .as_millis() as u64
    }

    fn finished_at(&self) -> Option<Instant> {
        match self.lifecycle {
            JobLifecycle::Running { .. } => None,
            JobLifecycle::Finished { finished_at, .. } => Some(finished_at),
        }
    }

    fn retained_memory_bytes(&self) -> usize {
        let final_output_bytes = self
            .finished_rx
            .borrow()
            .as_ref()
            .map_or(0, |output| output.text.capacity());
        self.command
            .capacity()
            .saturating_add(self.output.retained_memory_bytes())
            .saturating_add(final_output_bytes)
    }

    fn exit_code(&self) -> Option<i32> {
        match self.lifecycle {
            JobLifecycle::Running { .. } => None,
            JobLifecycle::Finished { exit_code, .. } => exit_code,
        }
    }

    fn termination(&self) -> Option<JobTermination> {
        match self.lifecycle {
            JobLifecycle::Running { .. } => None,
            JobLifecycle::Finished { termination, .. } => Some(termination),
        }
    }

    /// Asks the call that waits for the job to leave it running. `None` when no
    /// call can, or one was asked already.
    fn detach_switch(&self) -> Option<&watch::Sender<bool>> {
        let JobVisibility::Foreground {
            follower: Some(follower),
        } = &self.visibility
        else {
            return None;
        };
        follower.detach_tx.as_ref().filter(|asked| !*asked.borrow())
    }

    /// Whether a background job will notify, or has notified, its owner of
    /// its completion.
    fn awaited(&self) -> bool {
        matches!(
            self.visibility,
            JobVisibility::Background {
                notification: NotificationState::Pending | NotificationState::Sent
            }
        )
    }

    fn request_stop(&mut self, disposition: StopDisposition) -> JobStopRequest {
        let restore_notification = match disposition {
            StopDisposition::AwaitFinish => match &mut self.visibility {
                JobVisibility::Background { notification }
                    if matches!(notification, NotificationState::Pending) =>
                {
                    *notification = NotificationState::Suppressed;
                    true
                }
                _ => false,
            },
            StopDisposition::RemoveOnFinish => {
                self.visibility = JobVisibility::RemoveOnFinish;
                false
            }
        };
        let stop_tx = match &mut self.lifecycle {
            JobLifecycle::Running { stop_tx } => stop_tx.take(),
            JobLifecycle::Finished { .. } => None,
        };
        JobStopRequest {
            stop_tx,
            finished_rx: self.finished_rx.clone(),
            terminator: self.terminator.clone(),
            restore_notification,
        }
    }

    fn info(&self, id: &str) -> JobInfo {
        JobInfo {
            id: id.to_owned(),
            pid: self.pid,
            command: self.command.clone(),
            description: self.description.clone(),
            cwd: Some(self.cwd.clone()),
            started_at_ms: self.started_at_ms,
            elapsed_ms: self.elapsed_ms(),
            running: !self.is_finished(),
            awaited: self.awaited(),
            exit_code: self.exit_code(),
            termination: self.termination(),
        }
    }

    fn snapshot_output(&self) -> JobOutput {
        JobOutput {
            pid: self.pid,
            text: self.output.format_text(),
            running: !self.is_finished(),
            exit_code: self.exit_code(),
            termination: self.termination(),
            elapsed_ms: self.elapsed_ms(),
        }
    }
}

#[derive(Clone)]
pub struct JobSupervisor(Arc<JobSupervisorInner>);

struct ForegroundRegistration {
    supervisor: Arc<JobSupervisorInner>,
    id: String,
    order: u64,
    active: bool,
}

impl ForegroundRegistration {
    fn disarm(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Ok(mut jobs) = self.supervisor.jobs.lock() {
            if let Some(job) = jobs.get_mut(&self.id) {
                if let JobVisibility::Foreground { follower } = &mut job.visibility {
                    if follower
                        .as_ref()
                        .is_some_and(|state| state.order == self.order)
                    {
                        *follower = None;
                    }
                }
            }
        }
    }

    fn background(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        mark_job_background(&self.supervisor, &self.id, self.order);
    }
}

impl Drop for ForegroundRegistration {
    fn drop(&mut self) {
        if self.active {
            mark_job_background(&self.supervisor, &self.id, self.order);
        }
    }
}

struct JobFollower {
    id: String,
    lines_rx: mpsc::Receiver<String>,
    finished_rx: watch::Receiver<Option<JobOutput>>,
    detach_rx: Option<watch::Receiver<bool>>,
    registration: ForegroundRegistration,
}

enum FollowEvent {
    Line(String),
    Detached,
    Finished(JobOutput),
}

impl JobFollower {
    async fn next_event(&mut self) -> FollowEvent {
        loop {
            if self
                .detach_rx
                .as_ref()
                .is_some_and(|receiver| *receiver.borrow())
            {
                return FollowEvent::Detached;
            }
            if let Some(output) = self.finished_rx.borrow().clone() {
                if let Ok(line) = self.lines_rx.try_recv() {
                    return FollowEvent::Line(line);
                }
                return FollowEvent::Finished(output);
            }
            tokio::select! {
                biased;
                changed = async {
                    match self.detach_rx.as_mut() {
                        Some(receiver) => receiver.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if changed.is_ok()
                        && self.detach_rx.as_ref().is_some_and(|receiver| *receiver.borrow())
                    {
                        return FollowEvent::Detached;
                    }
                }
                line = self.lines_rx.recv() => {
                    if let Some(line) = line {
                        return FollowEvent::Line(line);
                    }
                }
                changed = self.finished_rx.changed() => {
                    if changed.is_err() || self.finished_rx.borrow().is_some() {
                        continue;
                    }
                }
            }
        }
    }

    fn background(&mut self) {
        self.registration.background();
    }

    fn disarm(&mut self) {
        self.registration.disarm();
    }
}

struct LiveOutput {
    tx: mpsc::Sender<String>,
    lines: usize,
    bytes: usize,
    truncated: bool,
}

impl LiveOutput {
    fn push(&mut self, line: &str) {
        if self.truncated {
            return;
        }
        let separator = usize::from(self.lines > 0);
        let next_bytes = self
            .bytes
            .saturating_add(separator)
            .saturating_add(line.len());
        if self.lines >= crate::output_limit::DEFAULT_MAX_LINES
            || next_bytes > crate::output_limit::DEFAULT_MAX_BYTES
            || self.tx.capacity() <= 1
        {
            self.truncate();
            return;
        }
        match self.tx.try_send(line.to_string()) {
            Ok(()) => {
                self.lines += 1;
                self.bytes = next_bytes;
            }
            Err(mpsc::error::TrySendError::Full(_)) => self.truncate(),
            Err(mpsc::error::TrySendError::Closed(_)) => self.truncated = true,
        }
    }

    fn truncate(&mut self) {
        self.truncated = true;
        let _ = self.tx.try_send(LIVE_OUTPUT_TRUNCATION_NOTICE.to_string());
    }
}

impl JobSupervisor {
    /// A supervisor of the jobs it starts in `workspace`.
    pub fn new(workspace: Arc<dyn Workspace>) -> Self {
        Self(Arc::new(JobSupervisorInner {
            jobs: Mutex::new(HashMap::new()),
            saved_outputs: Mutex::new(VecDeque::new()),
            completion_tx: Mutex::new(None),
            pending_completions: Mutex::new(HashSet::new()),
            position: AtomicUsize::new(0),
            running_slots: Arc::new(tokio::sync::Semaphore::new(MAX_RUNNING_JOBS)),
            workspace,
        }))
    }

    /// Run a supervised shell job while following its bounded live output.
    /// Dropping the foreground view never transfers the child: the supervisor
    /// owns the same registered job until it exits or is stopped.
    pub async fn run(
        &self,
        command: &str,
        config: JobRunConfig,
        mut on_line: impl FnMut(String),
    ) -> JobRunOutput {
        if config
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return JobRunOutput::stopped("cancelled".into());
        }

        let mut follower = match self
            .start_foreground(
                command,
                config.description,
                &config.shell,
                &config.cwd,
                config.started_at,
                config.waiting_call,
            )
            .await
        {
            Ok(follower) => follower,
            Err(error) => {
                return JobRunOutput::failed(error.to_string());
            }
        };
        let id = follower.id.clone();
        let deadline = config
            .timeout
            .map(|timeout| (tokio::time::Instant::now() + timeout, timeout));

        loop {
            enum RunTick {
                Cancel,
                Follow(FollowEvent),
                Timeout(Duration),
            }

            let tick = tokio::select! {
                biased;
                _ = async {
                    if let Some(cancel) = config.cancel.as_ref() {
                        cancel.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => RunTick::Cancel,
                event = follower.next_event() => RunTick::Follow(event),
                timeout = async {
                    if let Some((deadline, timeout)) = deadline {
                        tokio::time::sleep_until(deadline).await;
                        timeout
                    } else {
                        std::future::pending::<Duration>().await
                    }
                } => RunTick::Timeout(timeout),
            };

            match tick {
                RunTick::Cancel => match self.stop(&id).await {
                    Ok(_) => {
                        follower.disarm();
                        let output = JobRunOutput::stopped("cancelled".into());
                        on_line(output.content.clone());
                        return output;
                    }
                    Err(error) => {
                        follower.background();
                        let content = format!(
                            "cancellation failed: {error}; continuing in background as {id}"
                        );
                        on_line(content.clone());
                        return JobRunOutput {
                            is_error: true,
                            ..JobRunOutput::backgrounded(content, id)
                        };
                    }
                },
                RunTick::Follow(FollowEvent::Line(line)) => on_line(line),
                RunTick::Follow(FollowEvent::Detached) => {
                    follower.background();
                    let content = format!(
                        "moved to background as {id}, you'll be notified when it completes"
                    );
                    on_line(content.clone());
                    return JobRunOutput::backgrounded(content, id);
                }
                RunTick::Follow(FollowEvent::Finished(output)) => {
                    follower.disarm();
                    self.remove(&id);
                    return output.into();
                }
                RunTick::Timeout(timeout) if config.background_on_timeout => {
                    follower.background();
                    let content = format!(
                        "timed out after {:.0}s; moved to background as {id}, you'll be notified when it completes",
                        timeout.as_secs_f64()
                    );
                    on_line(content.clone());
                    return JobRunOutput {
                        timed_out: true,
                        ..JobRunOutput::backgrounded(content, id)
                    };
                }
                RunTick::Timeout(timeout) => match self.stop(&id).await {
                    Ok(_) => {
                        follower.disarm();
                        let content = format!("timed out after {:.0}s", timeout.as_secs_f64());
                        on_line(content.clone());
                        return JobRunOutput {
                            timed_out: true,
                            ..JobRunOutput::stopped(content)
                        };
                    }
                    Err(error) => {
                        follower.background();
                        let content = format!(
                            "timed out after {:.0}s; termination failed: {error}; continuing in background as {id}",
                            timeout.as_secs_f64()
                        );
                        on_line(content.clone());
                        return JobRunOutput {
                            is_error: true,
                            timed_out: true,
                            ..JobRunOutput::backgrounded(content, id)
                        };
                    }
                },
            }
        }
    }

    pub fn set_completion_sender(&self, tx: mpsc::UnboundedSender<JobCompletion>) {
        *self.0.completion_tx.lock().unwrap() = Some(tx);
    }

    pub async fn spawn_background(
        &self,
        command: &str,
        shell: &ShellSpec,
        cwd: &Path,
        started_at: Instant,
    ) -> io::Result<String> {
        self.spawn_background_with_notification(command, None, shell, cwd, started_at, true)
            .await
    }

    pub async fn spawn_background_with_notification(
        &self,
        command: &str,
        description: Option<String>,
        shell: &ShellSpec,
        cwd: &Path,
        started_at: Instant,
        notify_on_completion: bool,
    ) -> io::Result<String> {
        let start = JobStart::Background {
            notify: notify_on_completion,
        };
        self.spawn_job(command, description, shell, cwd, started_at, start)
            .await
            .map(|(id, _)| id)
    }

    /// The running jobs nobody waits for, such as servers.
    pub fn unattended(&self) -> Vec<UnattendedJob> {
        let jobs = self.0.jobs.lock().unwrap();
        let mut unattended: Vec<_> = jobs
            .values()
            .filter(|job| !job.is_finished())
            .filter(|job| !matches!(job.visibility, JobVisibility::RemoveOnFinish))
            .filter_map(|job| Some((job.started_at, job.unattended.clone()?)))
            .collect();
        unattended.sort_by_key(|(started_at, _)| *started_at);
        unattended.into_iter().map(|(_, job)| job).collect()
    }

    /// Runs an unattended job of the process this one took over from in
    /// `shell`, confined as before. It keeps its id and output path, so
    /// whoever knew them can go on using them.
    pub async fn run_again(
        &self,
        job: UnattendedJob,
        shell: &ShellSpec,
        started_at: Instant,
    ) -> io::Result<()> {
        let shell = ShellSpec {
            sandbox: job.sandbox,
            ..shell.clone()
        };
        let start = JobStart::Again {
            id: job.id,
            output_path: job.output_path,
        };
        self.spawn_job(
            &job.command,
            job.description,
            &shell,
            &job.cwd,
            started_at,
            start,
        )
        .await
        .map(drop)
    }

    pub fn has_pending_continuation(&self) -> bool {
        let pending_job = self.0.jobs.lock().unwrap().values().any(|job| {
            matches!(
                job.visibility,
                JobVisibility::Background {
                    notification: NotificationState::Pending | NotificationState::Sent
                }
            )
        });
        pending_job || !self.0.pending_completions.lock().unwrap().is_empty()
    }

    /// Marks the completion of job `id` handled. Returns whether its owner
    /// still wants it: `false` for a job [`Self::dismiss_awaited_after`]
    /// dismissed.
    pub fn acknowledge_completion(&self, id: &str) -> bool {
        let dismissed = self.0.jobs.lock().unwrap().get(id).is_some_and(|job| {
            matches!(
                job.visibility,
                JobVisibility::Background {
                    notification: NotificationState::Dismissed
                }
            )
        });
        acknowledge_job_completion(&self.0, id);
        !dismissed
    }

    /// Sets the session position that jobs started from now on record, such
    /// as the length of the conversation history.
    pub fn set_position(&self, position: usize) {
        self.0.position.store(position, Ordering::Relaxed);
    }

    /// Stops the background jobs started after session position `position`
    /// that would notify on completion, and drops their completions. Jobs
    /// that do not notify, such as servers, keep running. Returns how many
    /// jobs still ran.
    pub fn dismiss_awaited_after(&self, position: usize) -> usize {
        let requests = {
            let mut jobs = self.0.jobs.lock().unwrap();
            let mut pending = self.0.pending_completions.lock().unwrap();
            let mut requests = Vec::new();
            for (id, job) in jobs.iter_mut() {
                if job.position <= position || !job.awaited() {
                    continue;
                }
                pending.remove(id);
                if job.is_finished() {
                    job.visibility = JobVisibility::Background {
                        notification: NotificationState::Dismissed,
                    };
                } else {
                    requests.push(job.request_stop(StopDisposition::RemoveOnFinish));
                }
            }
            requests
        };
        let running = requests.len();
        for mut request in requests {
            request.signal();
            request.terminator.terminate();
        }
        running
    }

    async fn start_foreground(
        &self,
        command: &str,
        description: Option<String>,
        shell: &ShellSpec,
        cwd: &Path,
        started_at: Instant,
        waiting_call: Option<String>,
    ) -> io::Result<JobFollower> {
        let start = JobStart::Foreground { waiting_call };
        self.spawn_job(command, description, shell, cwd, started_at, start)
            .await
            .map(|(_, follower)| follower.expect("foreground jobs have a follower"))
    }

    async fn spawn_job(
        &self,
        command: &str,
        description: Option<String>,
        shell: &ShellSpec,
        cwd: &Path,
        started_at: Instant,
        start: JobStart,
    ) -> io::Result<(String, Option<JobFollower>)> {
        let running_permit = Arc::clone(&self.0.running_slots)
            .try_acquire_owned()
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("shell job limit reached ({MAX_RUNNING_JOBS})"),
                )
            })?;
        let (id, log, background, waiting_call) = match start {
            JobStart::Foreground { waiting_call } => (new_job_id(), None, None, waiting_call),
            JobStart::Background { notify } => {
                (new_job_id(), Some(OutputLog::new()?), Some(notify), None)
            }
            JobStart::Again { id, output_path } => {
                let log = match output_path.map(|path| OutputLog::at(&path)) {
                    Some(Ok(log)) => log,
                    _ => OutputLog::new()?,
                };
                (id, Some(log), Some(false), None)
            }
        };
        let unattended = (background == Some(false)).then(|| UnattendedJob {
            id: id.clone(),
            command: command.to_owned(),
            description: description.clone(),
            cwd: cwd.to_path_buf(),
            sandbox: shell.sandbox.clone(),
            output_path: log.as_ref().map(|log| log.path.to_path_buf()),
        });
        let mut args = shell.args.clone();
        args.push(command.to_string());
        let mut process = self
            .0
            .workspace
            .spawn(ProcessSpec {
                program: shell.program.clone(),
                args,
                cwd: cwd.to_path_buf(),
                env: shell.env.clone(),
                stdin: None,
                sandbox: shell.sandbox.clone(),
                kind: ProcessKind::Job,
            })
            .await?;
        let pid = process.pid();
        let terminator = process.terminator();
        let stdout = process
            .take_stdout()
            .expect("supervised jobs always pipe stdout");
        let stderr = process
            .take_stderr()
            .expect("supervised jobs always pipe stderr");
        let stdout_reader = LossyLines::new(BufReader::new(stdout));
        let stderr_reader = LossyLines::new(BufReader::new(stderr));
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let (finished_tx, finished_rx) = watch::channel(None);

        let (live_output, follower, visibility) = if let Some(notify) = background {
            (
                None,
                None,
                JobVisibility::Background {
                    notification: if notify {
                        NotificationState::Pending
                    } else {
                        NotificationState::Delivered
                    },
                },
            )
        } else {
            let (lines_tx, lines_rx) = mpsc::channel(64);
            let (detach_tx, detach_rx) = if waiting_call.is_some() {
                let (tx, rx) = watch::channel(false);
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let order = NEXT_FOLLOWER_ID.fetch_add(1, Ordering::Relaxed);
            let follower = JobFollower {
                id: id.clone(),
                lines_rx,
                finished_rx: finished_rx.clone(),
                detach_rx,
                registration: ForegroundRegistration {
                    supervisor: Arc::clone(&self.0),
                    id: id.clone(),
                    order,
                    active: true,
                },
            };
            (
                Some(LiveOutput {
                    tx: lines_tx,
                    lines: 0,
                    bytes: 0,
                    truncated: false,
                }),
                Some(follower),
                JobVisibility::Foreground {
                    follower: Some(ForegroundFollower { order, detach_tx }),
                },
            )
        };

        let job = Job {
            pid,
            output: OutputLimiter::default(),
            log,
            lifecycle: JobLifecycle::Running {
                stop_tx: Some(stop_tx),
            },
            visibility,
            waiting_call,
            command: limit_text_tail_with_max_bytes(command, DEFAULT_MAX_BYTES),
            description,
            cwd: cwd.to_path_buf(),
            unattended,
            started_at,
            started_at_ms: protocol::clock::unix_ms(SystemTime::now()),
            position: self.0.position.load(Ordering::Relaxed),
            finished_rx,
            printed: watch::channel(0).0,
            terminator,
        };
        self.0.jobs.lock().unwrap().insert(id.clone(), job);

        tokio::spawn(supervise_job(JobTask {
            supervisor: Arc::clone(&self.0),
            id: id.clone(),
            process,
            stdout: stdout_reader,
            stderr: stderr_reader,
            stop_rx,
            finished_tx,
            live_output,
            _running_permit: running_permit,
            _lease: shell.lease.clone(),
        }));
        Ok((id, follower))
    }

    /// The jobs a tool call waits for and can leave running in the
    /// background: the ID of each and its call.
    pub fn foreground_work(&self) -> Vec<(String, String)> {
        let jobs = self.0.jobs.lock().unwrap();
        jobs.iter()
            .filter(|(_, job)| job.detach_switch().is_some())
            .filter_map(|(id, job)| Some((id.clone(), job.waiting_call.clone()?)))
            .collect()
    }

    /// Whether tool call `call_id` left its job running in the background, or
    /// was asked to.
    pub fn call_in_background(&self, call_id: &str) -> bool {
        let jobs = self.0.jobs.lock().unwrap();
        jobs.values()
            .filter(|job| job.waiting_call.as_deref() == Some(call_id))
            .any(|job| job.detach_switch().is_none())
    }

    /// Asks each call of `foreground_work` to leave its job running in the
    /// background. Returns whether it asked any.
    pub fn detach_foreground(&self) -> bool {
        let jobs = self.0.jobs.lock().unwrap();
        let mut asked = false;
        for switch in jobs.values().filter_map(Job::detach_switch) {
            asked |= switch.send(true).is_ok();
        }
        asked
    }

    pub(crate) fn output_path(&self, id: &str) -> Option<PathBuf> {
        Some(self.output_log(id)?.path.to_path_buf())
    }

    pub(crate) fn output_log(&self, id: &str) -> Option<Arc<OutputLog>> {
        self.0.jobs.lock().unwrap().get(id)?.log.clone()
    }

    pub(crate) fn save_output(&self, text: &str) -> io::Result<PathBuf> {
        let log = OutputLog::create(Some(text))?;
        let path = log.path.to_path_buf();
        let mut saved = self.0.saved_outputs.lock().unwrap();
        saved.push_back(log);
        if saved.len() > MAX_COMPLETED_JOBS {
            saved.pop_front();
        }
        Ok(path)
    }

    /// Returns bounded output without draining or removing the job.
    pub fn snapshot_output(&self, id: &str) -> Result<JobOutput, String> {
        let jobs = self.0.jobs.lock().unwrap();
        let job = jobs
            .get(id)
            .ok_or_else(|| format!("no process with id '{id}'"))?;
        Ok(job.snapshot_output())
    }

    /// Follows the output of job `id`, from the start of what is retained.
    pub fn follow(&self, id: &str) -> Result<OutputFollower, String> {
        let jobs = self.0.jobs.lock().unwrap();
        let job = jobs
            .get(id)
            .ok_or_else(|| format!("no process with id '{id}'"))?;
        Ok(OutputFollower {
            supervisor: self.clone(),
            id: id.to_owned(),
            read: 0,
            printed: job.printed.subscribe(),
            finished: job.finished_rx.clone(),
        })
    }

    /// Stops job `id` and waits for it. A background job stays listed among
    /// the finished ones; a foreground job belongs to its runner.
    pub async fn stop(&self, id: &str) -> Result<JobOutput, String> {
        let mut request = {
            let mut jobs = self.0.jobs.lock().unwrap();
            jobs.get_mut(id)
                .ok_or_else(|| format!("no process with id '{id}'"))?
                .request_stop(StopDisposition::AwaitFinish)
        };
        request.signal();
        if request.finished_rx.borrow().is_none() {
            let stopped =
                tokio::time::timeout(Duration::from_secs(2), request.finished_rx.changed()).await;
            if !matches!(stopped, Ok(Ok(()))) || request.finished_rx.borrow().is_none() {
                request.terminator.terminate();
                let _ = tokio::time::timeout(Duration::from_secs(2), request.finished_rx.changed())
                    .await;
            }
        }
        let Some(output) = request.finished_rx.borrow().clone() else {
            let completion = if request.restore_notification {
                let mut jobs = self.0.jobs.lock().unwrap();
                jobs.get_mut(id).and_then(|job| {
                    if let JobVisibility::Background { notification } = &mut job.visibility {
                        if matches!(notification, NotificationState::Suppressed) {
                            *notification = NotificationState::Pending;
                        }
                    }
                    completion_if_ready(&self.0, id, job)
                })
            } else {
                None
            };
            if let Some(completion) = completion {
                send_job_completion(&self.0, completion);
            }
            return Err(format!(
                "job '{id}' did not stop after containment termination"
            ));
        };
        self.0.jobs.lock().unwrap().retain(|job_id, job| {
            job_id != id || matches!(job.visibility, JobVisibility::Background { .. })
        });
        Ok(output)
    }

    fn remove(&self, id: &str) {
        self.0.jobs.lock().unwrap().remove(id);
    }

    pub fn job_state(&self, id: &str) -> Option<BackgroundJobState> {
        let jobs = self.0.jobs.lock().unwrap();
        let job = jobs.get(id)?;
        Some(match job.lifecycle {
            JobLifecycle::Running { .. } => BackgroundJobState::Running,
            JobLifecycle::Finished {
                exit_code,
                termination,
                finished_at,
            } => BackgroundJobState::Ended(
                protocol::BackgroundOutcome::of_process(termination, exit_code),
                Some(finished_at),
            ),
        })
    }

    pub fn running_count(&self) -> usize {
        self.0
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|job| {
                !job.is_finished() && !matches!(job.visibility, JobVisibility::RemoveOnFinish)
            })
            .count()
    }

    /// The running jobs, oldest first.
    pub fn list(&self) -> Vec<JobInfo> {
        self.snapshot_jobs(false).0
    }

    /// Read both groups under one lock so a job finishing during refresh
    /// cannot appear twice. Running jobs are oldest first, finished background
    /// jobs newest first.
    pub fn snapshot_jobs(&self, include_finished: bool) -> (Vec<JobInfo>, Vec<JobInfo>) {
        let jobs = self.0.jobs.lock().unwrap();
        let mut running = Vec::new();
        let mut finished = Vec::new();
        for (id, job) in jobs.iter() {
            if matches!(job.visibility, JobVisibility::RemoveOnFinish) {
                continue;
            }
            if !job.is_finished() {
                running.push((job.started_at, job.info(id)));
            } else if include_finished && matches!(job.visibility, JobVisibility::Background { .. })
            {
                finished.push((job.finished_at(), job.info(id)));
            }
        }
        drop(jobs);
        running.sort_by_key(|(started_at, _)| *started_at);
        finished.sort_by_key(|(finished_at, _)| std::cmp::Reverse(*finished_at));
        (
            running.into_iter().map(|(_, job)| job).collect(),
            finished.into_iter().map(|(_, job)| job).collect(),
        )
    }

    pub fn clear(&self) {
        self.0.saved_outputs.lock().unwrap().clear();
        let jobs = {
            let mut registered = self.0.jobs.lock().unwrap();
            let mut jobs = Vec::with_capacity(registered.len());
            registered.retain(|_, job| {
                if job.is_finished() {
                    return false;
                }
                jobs.push(job.request_stop(StopDisposition::RemoveOnFinish));
                true
            });
            self.0.pending_completions.lock().unwrap().clear();
            jobs
        };
        for mut request in jobs {
            request.signal();
            request.terminator.terminate();
        }
    }

    /// Clears every job and waits until their processes are gone, so ports
    /// and other resources they held are free again.
    pub async fn clear_and_wait(&self) {
        let running: Vec<_> = {
            let jobs = self.0.jobs.lock().unwrap();
            jobs.values()
                .filter(|job| !job.is_finished())
                .map(|job| job.finished_rx.clone())
                .collect()
        };
        self.clear();
        for mut finished in running {
            let _ = finished.wait_for(Option::is_some).await;
        }
    }
}

struct JobTask {
    supervisor: Arc<JobSupervisorInner>,
    id: String,
    process: Box<dyn Process>,
    stdout: LossyLines<BufReader<ProcessOutput>>,
    stderr: LossyLines<BufReader<ProcessOutput>>,
    stop_rx: mpsc::Receiver<()>,
    finished_tx: watch::Sender<Option<JobOutput>>,
    live_output: Option<LiveOutput>,
    _running_permit: tokio::sync::OwnedSemaphorePermit,
    _lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

async fn publish_log(supervisor: &Arc<JobSupervisorInner>, id: &str) {
    let log = supervisor
        .jobs
        .lock()
        .unwrap()
        .get(id)
        .and_then(|job| job.log.clone());
    if let Some(log) = log {
        let supervisor = Arc::clone(supervisor);
        let id = id.to_owned();
        let _ = tokio::task::spawn_blocking(move || log.publish(&supervisor, &id)).await;
    }
}

async fn supervise_job(task: JobTask) {
    let JobTask {
        supervisor,
        id,
        mut process,
        mut stdout,
        mut stderr,
        mut stop_rx,
        finished_tx,
        mut live_output,
        _running_permit,
        _lease,
    } = task;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut child_done = false;
    let mut exit_code = None;
    let mut stopped = false;
    let mut dirty = false;
    let flush = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(flush);

    while !stdout_done || !stderr_done || !child_done {
        enum JobTick {
            Flush,
            Stop,
            Stdout(io::Result<Option<String>>),
            Stderr(io::Result<Option<String>>),
            Exit(io::Result<Option<i32>>),
        }

        let tick = tokio::select! {
            biased;
            _ = stop_rx.recv(), if !stopped => JobTick::Stop,
            _ = &mut flush, if dirty => JobTick::Flush,
            line = stdout.next_line(), if !stdout_done => JobTick::Stdout(line),
            line = stderr.next_line(), if !stderr_done => JobTick::Stderr(line),
            status = process.wait(), if !child_done => JobTick::Exit(status),
        };
        match tick {
            JobTick::Flush => {
                dirty = false;
                publish_log(&supervisor, &id).await;
            }
            JobTick::Stop => {
                stopped = true;
                process.terminate().await;
            }
            JobTick::Stdout(Ok(Some(line))) | JobTick::Stderr(Ok(Some(line))) => {
                if let Some(job) = supervisor.jobs.lock().unwrap().get_mut(&id) {
                    job.output.push_line(line.clone());
                    job.printed.send_replace(job.output.total_lines());
                    if job.log.is_some() && !dirty {
                        dirty = true;
                        flush
                            .as_mut()
                            .reset(tokio::time::Instant::now() + Duration::from_millis(150));
                    }
                }
                if let Some(output) = live_output.as_mut() {
                    output.push(&line);
                }
            }
            JobTick::Stdout(_) => stdout_done = true,
            JobTick::Stderr(_) => stderr_done = true,
            JobTick::Exit(status) => {
                exit_code = status.ok().flatten();
                child_done = true;
            }
        }
    }

    let out_of_memory = loop {
        tokio::select! {
            biased;
            _ = stop_rx.recv(), if !stopped => {
                stopped = true;
                process.terminate().await;
            }
            out_of_memory = process.settle() => break out_of_memory,
        }
    };
    let termination = if stopped {
        JobTermination::Stopped
    } else if out_of_memory {
        JobTermination::OutOfMemory
    } else if exit_code.is_some() {
        JobTermination::Exited
    } else {
        JobTermination::Signaled
    };
    let (completion, output, remove_on_finish) = {
        let mut jobs = supervisor.jobs.lock().unwrap();
        let Some(job) = jobs.get_mut(&id) else {
            return;
        };
        job.lifecycle = JobLifecycle::Finished {
            exit_code,
            termination,
            finished_at: Instant::now(),
        };
        let completion = completion_if_ready(&supervisor, &id, job);
        (
            completion,
            job.snapshot_output(),
            matches!(job.visibility, JobVisibility::RemoveOnFinish),
        )
    };
    publish_log(&supervisor, &id).await;
    let _ = finished_tx.send(Some(output));
    if let Some(completion) = completion {
        send_job_completion(&supervisor, completion);
    }
    if remove_on_finish {
        supervisor.jobs.lock().unwrap().remove(&id);
    } else {
        prune_completed_jobs(&mut supervisor.jobs.lock().unwrap(), &id);
    }
}

fn prune_completed_jobs(jobs: &mut HashMap<String, Job>, preserve_id: &str) {
    loop {
        let completed = jobs
            .iter()
            .filter(|(_, job)| job.is_finished())
            .map(|(id, job)| (id, job.retained_memory_bytes()))
            .collect::<Vec<_>>();
        let retained_bytes = completed
            .iter()
            .fold(0usize, |total, (_, bytes)| total.saturating_add(*bytes));
        if completed.len() <= MAX_COMPLETED_JOBS && retained_bytes <= MAX_COMPLETED_JOB_BYTES {
            return;
        }
        let oldest = jobs
            .iter()
            .filter(|(id, job)| id.as_str() != preserve_id && job.is_finished())
            .min_by_key(|(_, job)| job.finished_at())
            .map(|(id, _)| id.clone());
        let Some(oldest) = oldest else {
            return;
        };
        jobs.remove(&oldest);
    }
}

fn mark_job_background(supervisor: &Arc<JobSupervisorInner>, id: &str, order: u64) {
    let log = OutputLog::new().ok();
    let completion = {
        let mut jobs = supervisor.jobs.lock().unwrap();
        jobs.get_mut(id).and_then(|job| {
            let JobVisibility::Foreground {
                follower: Some(follower),
            } = &job.visibility
            else {
                return None;
            };
            if follower.order != order {
                return None;
            }
            job.visibility = JobVisibility::Background {
                notification: NotificationState::Pending,
            };
            job.log = log.clone();
            completion_if_ready(supervisor, id, job)
        })
    };
    if let Some(log) = log {
        let _ = log.publish(supervisor, id);
    }
    if let Some(completion) = completion {
        send_job_completion(supervisor, completion);
    }
}

fn completion_if_ready(
    supervisor: &JobSupervisorInner,
    id: &str,
    job: &mut Job,
) -> Option<JobCompletion> {
    let JobLifecycle::Finished {
        exit_code,
        termination,
        ..
    } = job.lifecycle
    else {
        return None;
    };
    let JobVisibility::Background { notification } = &mut job.visibility else {
        return None;
    };
    if !matches!(notification, NotificationState::Pending) {
        return None;
    }
    *notification = NotificationState::Sent;
    // Delivery can outlive the bounded output snapshot or an explicit read.
    supervisor
        .pending_completions
        .lock()
        .unwrap()
        .insert(id.to_string());
    Some(JobCompletion {
        id: id.to_string(),
        name: protocol::process_name(job.description.as_deref(), &job.command),
        exit_code,
        termination,
        output: job.output.format_text(),
    })
}

fn send_job_completion(supervisor: &JobSupervisorInner, completion: JobCompletion) {
    let id = completion.id.clone();
    let sender = supervisor.completion_tx.lock().unwrap().clone();
    if sender.is_none_or(|sender| sender.send(completion).is_err()) {
        acknowledge_job_completion(supervisor, &id);
    }
}

fn acknowledge_job_completion(supervisor: &JobSupervisorInner, id: &str) {
    if let Some(job) = supervisor.jobs.lock().unwrap().get_mut(id) {
        if let JobVisibility::Background { notification } = &mut job.visibility {
            if matches!(notification, NotificationState::Sent) {
                *notification = NotificationState::Delivered;
            }
        }
    }
    supervisor.pending_completions.lock().unwrap().remove(id);
}

/// Where work a tool call left running in the background stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundJobState {
    Running,
    /// How it ended, and when if that is known.
    Ended(protocol::BackgroundOutcome, Option<Instant>),
    /// Nothing runs it anymore and nothing reported how it ended, such as a
    /// job of a session that ended.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_limit::TRUNCATION_NOTICE;
    use crate::workspace::LocalWorkspace;
    #[cfg(target_os = "linux")]
    use smelt_process::scope;
    use std::process::Stdio;

    fn supervisor() -> JobSupervisor {
        JobSupervisor::new(Arc::new(LocalWorkspace::new()))
    }

    fn process_group_supervisor() -> JobSupervisor {
        JobSupervisor::new(Arc::new(LocalWorkspace::process_groups_only()))
    }

    fn test_cwd() -> PathBuf {
        std::env::current_dir().expect("test process has a current directory")
    }

    fn finished_rx() -> watch::Receiver<Option<JobOutput>> {
        watch::channel(None).1
    }

    fn job_fixture(
        lines: Vec<&str>,
        finished: bool,
        exit_code: Option<i32>,
        started_at: Instant,
        finished_at: Option<Instant>,
    ) -> Job {
        let mut output = OutputLimiter::default();
        for line in lines {
            output.push_line(line.to_string());
        }
        Job {
            pid: None,
            output,
            log: None,
            lifecycle: if finished {
                JobLifecycle::Finished {
                    exit_code,
                    termination: JobTermination::Exited,
                    finished_at: finished_at.unwrap_or_else(Instant::now),
                }
            } else {
                JobLifecycle::Running { stop_tx: None }
            },
            visibility: JobVisibility::Background {
                notification: NotificationState::Pending,
            },
            waiting_call: None,
            command: "cmd".into(),
            description: None,
            cwd: test_cwd(),
            unattended: None,
            started_at,
            started_at_ms: 0,
            position: 0,
            finished_rx: finished_rx(),
            printed: watch::channel(0).0,
            terminator: Terminator::new(|| {}),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_follower_reads_each_line_once_and_then_how_the_job_ended() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let command = format!(
            "echo one; echo two; until [ -e '{}' ]; do sleep 0.02; done; echo three; exit 3",
            gate.display()
        );
        let supervisor = supervisor();
        let id = supervisor
            .spawn_background(&command, &Default::default(), &test_cwd(), Instant::now())
            .await
            .unwrap();
        let mut follower = supervisor.follow(&id).unwrap();
        let mut lines = Vec::new();
        while lines.len() < 2 {
            lines.extend(follower.next_lines().await.unwrap());
        }
        assert_eq!(follower.end(), None);
        std::fs::write(&gate, "").unwrap();
        while let Some(more) = follower.next_lines().await {
            lines.extend(more);
        }
        assert_eq!(lines, ["one", "two", "three"]);
        assert_eq!(follower.end(), Some((JobTermination::Exited, Some(3))));

        let mut late = supervisor.follow(&id).unwrap();
        assert_eq!(late.next_lines().await.unwrap(), lines);
        assert_eq!(late.next_lines().await, None);
    }

    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[cfg(unix)]
    async fn wait_for_process_exit(pid: u32) {
        let deadline = tokio::time::Instant::now() + smelt_test_support::wait::WATCHDOG;
        while process_exists(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "process {pid} was still alive after supervisor clear"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn run_git(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("git command spawns");
        assert!(
            out.status.success(),
            "git {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn shell_quote_path(path: &std::path::Path) -> String {
        let text = path.to_string_lossy();
        format!("'{}'", text.replace('\'', "'\\''"))
    }

    /// Wait until the supervisor's only job has printed `started`.
    async fn wait_for_started_job(supervisor: &JobSupervisor) -> String {
        let id = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            loop {
                if let Some(job) = supervisor.list().into_iter().next() {
                    break job.id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("foreground job did not start");
        wait_for_snapshot(supervisor, &id, |out| out.text.contains("started")).await;
        id
    }

    async fn wait_for_snapshot(
        supervisor: &JobSupervisor,
        id: &str,
        mut predicate: impl FnMut(&JobOutput) -> bool,
    ) -> JobOutput {
        let deadline = tokio::time::Instant::now() + smelt_test_support::wait::WATCHDOG;
        loop {
            let snapshot = supervisor.snapshot_output(id).unwrap();
            if predicate(&snapshot) {
                return snapshot;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for process {id}; last snapshot: {snapshot:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn run_test_job(
        command: &str,
        config: JobRunConfig,
        on_line: impl FnMut(String),
    ) -> JobRunOutput {
        process_group_supervisor()
            .run(command, config, on_line)
            .await
    }

    #[test]
    fn live_output_reserves_channel_space_for_one_truncation_notice() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut output = LiveOutput {
            tx,
            lines: 0,
            bytes: 0,
            truncated: false,
        };

        for index in 0..10 {
            output.push(&format!("line-{index}"));
        }
        drop(output);

        let mut received = Vec::new();
        while let Ok(line) = rx.try_recv() {
            received.push(line);
        }
        assert_eq!(received.len(), 4);
        assert_eq!(
            received
                .iter()
                .filter(|line| line.as_str() == LIVE_OUTPUT_TRUNCATION_NOTICE)
                .count(),
            1
        );
        assert_eq!(
            received.last().map(String::as_str),
            Some(LIVE_OUTPUT_TRUNCATION_NOTICE)
        );
    }

    #[tokio::test]
    async fn streaming_preserves_unicode_lines_and_callbacks() {
        let first = "besta\u{308}tigt 日本 👩\u{200d}💻";
        let second = "confirme\u{301}e 🇨🇦";
        let mut streamed = Vec::new();
        let out = run_test_job(
            "printf 'besta'; printf '\\314'; sleep 0.01; printf '\\210tigt 日本 👩‍💻\\n'; printf 'confirmée 🇨🇦\\n' >&2",
            JobRunConfig {
description: None,
                timeout: Some(Duration::from_secs(2)),
                shell: ShellSpec::default(),
                cwd: test_cwd(),
                started_at: Instant::now(),
                cancel: None,
                background_on_timeout: false,
                waiting_call: None,
            },
            |line| streamed.push(line),
        )
        .await;

        assert!(!out.is_error);
        assert_eq!(streamed, [first, second]);
        assert_eq!(out.content, format!("{first}\n{second}"));
    }

    #[tokio::test]
    async fn streaming_replaces_invalid_utf8_and_keeps_following_output() {
        let mut streamed = Vec::new();
        let out = run_test_job(
            "printf '\\377bad\\nok\\n'",
            JobRunConfig {
                description: None,
                timeout: Some(Duration::from_secs(2)),
                shell: ShellSpec::default(),
                cwd: test_cwd(),
                started_at: Instant::now(),
                cancel: None,
                background_on_timeout: false,
                waiting_call: None,
            },
            |line| streamed.push(line),
        )
        .await;

        assert!(!out.is_error);
        assert_eq!(streamed, ["\u{fffd}bad", "ok"]);
        assert_eq!(out.content, "\u{fffd}bad\nok");
    }

    #[tokio::test]
    async fn streaming_lines_reconstruct_the_terminal_result() {
        let mut lines = Vec::new();
        let out = run_test_job(
            "printf 'first\\nβeta\\n'",
            JobRunConfig {
                description: None,
                timeout: Some(Duration::from_secs(2)),
                shell: ShellSpec::default(),
                cwd: test_cwd(),
                started_at: Instant::now(),
                cancel: None,
                background_on_timeout: false,
                waiting_call: None,
            },
            |line| lines.push(line),
        )
        .await;

        assert!(!out.is_error);
        assert!(!out.timed_out);
        assert_eq!(lines, ["first", "βeta"]);
        assert_eq!(lines.join("\n"), out.content);
    }

    #[tokio::test]
    async fn high_volume_live_output_is_bounded_and_final_output_is_authoritative() {
        let mut lines = Vec::new();
        let out = run_test_job(
            "i=0; while [ $i -lt 3000 ]; do echo line-$i; i=$((i + 1)); done",
            JobRunConfig {
                description: None,
                timeout: Some(Duration::from_secs(5)),
                shell: ShellSpec::default(),
                cwd: test_cwd(),
                started_at: Instant::now(),
                cancel: None,
                background_on_timeout: false,
                waiting_call: None,
            },
            |line| lines.push(line),
        )
        .await;

        assert!(!out.is_error);
        assert!(lines.len() <= crate::output_limit::DEFAULT_MAX_LINES + 1);
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.as_str() == LIVE_OUTPUT_TRUNCATION_NOTICE)
                .count(),
            1
        );
        assert_eq!(
            lines.last().map(String::as_str),
            Some(LIVE_OUTPUT_TRUNCATION_NOTICE)
        );
        assert!(out.content.contains(TRUNCATION_NOTICE));
        assert!(out.content.ends_with("line-2999"));
        assert!(out.content.len() <= crate::output_limit::DEFAULT_MAX_BYTES + 256);
    }

    #[tokio::test]
    async fn background_job_replaces_invalid_utf8_in_unterminated_stderr() {
        let supervisor = process_group_supervisor();
        let id = supervisor
            .spawn_background(
                "printf '\\376bad\\nlast' >&2",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();

        let output = wait_for_snapshot(&supervisor, &id, |output| !output.running).await;
        assert_eq!(output.text, "\u{fffd}bad\nlast");
    }

    #[tokio::test]
    async fn streaming_timeout_returns_same_job_as_background() {
        let supervisor = process_group_supervisor();
        let mut lines = Vec::new();
        let out = supervisor
            .run(
                "echo start; sleep 5",
                JobRunConfig {
                    description: None,
                    timeout: Some(Duration::from_millis(100)),
                    shell: ShellSpec::default(),
                    cwd: test_cwd(),
                    started_at: Instant::now(),
                    cancel: None,
                    background_on_timeout: true,
                    waiting_call: None,
                },
                |line| lines.push(line),
            )
            .await;

        let id = out.background_id.expect("background job id");
        assert!(out.timed_out);
        assert!(!out.is_error);
        assert!(out.content.contains("you'll be notified when it completes"));
        assert_eq!(lines.first().map(String::as_str), Some("start"));
        assert_eq!(lines.last().map(String::as_str), Some(out.content.as_str()));
        assert_eq!(supervisor.running_count(), 1);
        let snapshot = supervisor.snapshot_output(&id).unwrap();
        assert!(snapshot.running);
        assert!(snapshot.text.contains("start"));
        let path = supervisor.output_path(&id).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "start\n");
        supervisor.stop(&id).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "start\n\nprocess was stopped\n"
        );
    }

    #[tokio::test]
    async fn streaming_timeout_still_applies_after_output_closes() {
        let out = tokio::time::timeout(
            smelt_test_support::wait::WATCHDOG,
            run_test_job(
                "exec >/dev/null 2>/dev/null; sleep 5",
                JobRunConfig {
                    description: None,
                    timeout: Some(Duration::from_millis(100)),
                    shell: ShellSpec::default(),
                    cwd: test_cwd(),
                    started_at: Instant::now(),
                    cancel: None,
                    background_on_timeout: false,
                    waiting_call: None,
                },
                |_| {},
            ),
        )
        .await
        .expect("streaming timeout should not wait for child exit");

        assert!(out.timed_out);
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn cancelling_foreground_job_terminates_and_removes_it() {
        let supervisor = process_group_supervisor();
        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let supervisor = supervisor.clone();
            let cancel = cancel.clone();
            async move {
                supervisor
                    .run(
                        "sleep 30",
                        JobRunConfig {
                            description: None,
                            timeout: None,
                            shell: ShellSpec::default(),
                            cwd: test_cwd(),
                            started_at: Instant::now(),
                            cancel: Some(cancel),
                            background_on_timeout: false,
                            waiting_call: None,
                        },
                        |_| {},
                    )
                    .await
            }
        });
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            while supervisor.running_count() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("foreground job did not start");

        cancel.cancel();
        let out = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, handle)
            .await
            .expect("cancelled job did not stop")
            .unwrap();

        assert_eq!(out.termination, Some(JobTermination::Stopped));
        assert_eq!(out.content, "cancelled");
        assert!(supervisor.list().is_empty());
    }

    #[tokio::test]
    async fn stopping_foreground_job_preserves_final_output_for_follower() {
        let supervisor = process_group_supervisor();
        let handle = tokio::spawn({
            let supervisor = supervisor.clone();
            async move {
                supervisor
                    .run(
                        "echo started; sleep 30",
                        JobRunConfig {
                            description: None,
                            timeout: None,
                            shell: ShellSpec::default(),
                            cwd: test_cwd(),
                            started_at: Instant::now(),
                            cancel: None,
                            background_on_timeout: false,
                            waiting_call: None,
                        },
                        |_| {},
                    )
                    .await
            }
        });
        let id = wait_for_started_job(&supervisor).await;

        let stopped = supervisor.stop(&id).await.unwrap();
        let followed = handle.await.unwrap();

        assert!(stopped.text.contains("started"));
        assert!(followed.content.contains("started"));
        assert_eq!(followed.termination, Some(JobTermination::Stopped));
        assert!(supervisor.list().is_empty());
    }

    #[tokio::test]
    async fn clearing_foreground_job_finishes_follower_and_hides_job() {
        let supervisor = process_group_supervisor();
        let handle = tokio::spawn({
            let supervisor = supervisor.clone();
            async move {
                supervisor
                    .run(
                        "echo started; sleep 30",
                        JobRunConfig {
                            description: None,
                            timeout: None,
                            shell: ShellSpec::default(),
                            cwd: test_cwd(),
                            started_at: Instant::now(),
                            cancel: None,
                            background_on_timeout: false,
                            waiting_call: None,
                        },
                        |_| {},
                    )
                    .await
            }
        });
        wait_for_started_job(&supervisor).await;

        supervisor.clear();
        assert!(supervisor.list().is_empty());
        assert_eq!(supervisor.running_count(), 0);

        let followed = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, handle)
            .await
            .expect("cleared foreground job did not finish")
            .unwrap();
        assert!(followed.content.contains("started"));
        assert_eq!(followed.termination, Some(JobTermination::Stopped));
        assert!(supervisor.0.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn streaming_foreground_can_become_background() {
        let supervisor = process_group_supervisor();
        let handle = tokio::spawn({
            let supervisor = supervisor.clone();
            async move {
                supervisor
                    .run(
                        "echo start; sleep 5",
                        JobRunConfig {
                            description: None,
                            timeout: Some(Duration::from_secs(5)),
                            shell: ShellSpec::default(),
                            cwd: test_cwd(),
                            started_at: Instant::now(),
                            cancel: None,
                            background_on_timeout: false,
                            waiting_call: Some("call".into()),
                        },
                        |_| {},
                    )
                    .await
            }
        });

        let deadline = tokio::time::Instant::now() + smelt_test_support::wait::WATCHDOG;
        loop {
            if supervisor.detach_foreground() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "streaming job never registered as detachable"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let out = handle.await.unwrap();
        let id = out.background_id.expect("background job id");
        assert!(!out.timed_out);
        assert!(!out.is_error);
        assert_eq!(supervisor.running_count(), 1);

        let snapshot =
            wait_for_snapshot(&supervisor, &id, |snapshot| snapshot.text.contains("start")).await;
        assert!(snapshot.running);
        let _ = supervisor.stop(&id).await;
    }

    #[tokio::test]
    async fn detach_moves_every_detachable_foreground_job() {
        let supervisor = process_group_supervisor();
        let mut followers = Vec::new();
        for call in [Some("a"), Some("b"), None] {
            let follower = supervisor
                .start_foreground(
                    "sleep 30",
                    None,
                    &ShellSpec::default(),
                    &test_cwd(),
                    Instant::now(),
                    call.map(str::to_owned),
                )
                .await
                .unwrap();
            followers.push(follower);
        }
        let work = supervisor.foreground_work();
        let mut calls: Vec<_> = work.iter().map(|(_, call)| call.as_str()).collect();
        calls.sort();
        assert_eq!(calls, ["a", "b"]);
        assert!(!supervisor.call_in_background("a"));

        assert!(supervisor.detach_foreground());
        // The calls count as in the background before they take the request.
        assert!(supervisor.foreground_work().is_empty());
        assert!(supervisor.call_in_background("a") && supervisor.call_in_background("b"));
        assert!(!supervisor.detach_foreground());
        for follower in &mut followers[..2] {
            assert!(matches!(follower.next_event().await, FollowEvent::Detached));
            follower.background();
        }

        assert!(supervisor.call_in_background("a") && supervisor.call_in_background("b"));
        assert_eq!(supervisor.running_count(), 3);
        supervisor.clear();
    }

    #[tokio::test]
    async fn dismiss_stops_only_awaited_jobs_started_after_position() {
        let supervisor = process_group_supervisor();
        let (tx, mut rx) = mpsc::unbounded_channel();
        supervisor.set_completion_sender(tx);
        let spawn = |command: &'static str, notify: bool| {
            let supervisor = supervisor.clone();
            async move {
                supervisor
                    .spawn_background_with_notification(
                        command,
                        None,
                        &ShellSpec::default(),
                        &test_cwd(),
                        Instant::now(),
                        notify,
                    )
                    .await
                    .unwrap()
            }
        };
        supervisor.set_position(1);
        let earlier = spawn("sleep 30", true).await;
        supervisor.set_position(3);
        let awaited = spawn("sleep 30", true).await;
        let server = spawn("sleep 30", false).await;
        let finished = spawn("true", true).await;
        let completion = rx.recv().await.expect("finished job completion");
        assert_eq!(completion.id, finished);

        assert_eq!(supervisor.dismiss_awaited_after(2), 1);

        let running: Vec<String> = supervisor.list().into_iter().map(|job| job.id).collect();
        assert!(running.contains(&earlier));
        assert!(running.contains(&server));
        assert!(!running.contains(&awaited));
        assert!(!supervisor.acknowledge_completion(&finished));
        assert!(supervisor.acknowledge_completion(&earlier));
        supervisor.clear();
    }

    #[tokio::test]
    async fn foreground_completion_does_not_send_background_notification() {
        let supervisor = process_group_supervisor();
        let (tx, mut rx) = mpsc::unbounded_channel();
        supervisor.set_completion_sender(tx);

        let out = supervisor
            .run(
                "echo done",
                JobRunConfig {
                    description: None,
                    timeout: Some(Duration::from_secs(2)),
                    shell: ShellSpec::default(),
                    cwd: test_cwd(),
                    started_at: Instant::now(),
                    cancel: None,
                    background_on_timeout: false,
                    waiting_call: None,
                },
                |_| {},
            )
            .await;

        assert_eq!(out.exit_code, Some(0));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn detach_wins_race_with_completion_and_notifies_once() {
        let supervisor = process_group_supervisor();
        let (tx, mut rx) = mpsc::unbounded_channel();
        supervisor.set_completion_sender(tx);
        let mut follower = supervisor
            .start_foreground(
                "echo done",
                None,
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
                Some("call".into()),
            )
            .await
            .unwrap();
        while follower.finished_rx.borrow().is_none() {
            follower.finished_rx.changed().await.unwrap();
        }

        assert!(supervisor.detach_foreground());
        assert!(matches!(follower.next_event().await, FollowEvent::Detached));
        follower.background();

        let completion = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completion.id, follower.id);
        assert_eq!(completion.termination, JobTermination::Exited);
        assert_eq!(completion.output, "done");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn supervisor_uses_opaque_job_ids() {
        let supervisor = process_group_supervisor();
        let id = supervisor
            .spawn_background(
                "sleep 5",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let snapshot = supervisor.snapshot_output(&id).unwrap();

        assert!(id.starts_with("proc_"));
        assert_ne!(
            Some(id.as_str()),
            snapshot.pid.map(|pid| pid.to_string()).as_deref()
        );
        assert_eq!(supervisor.running_count(), 1);
        let _ = supervisor.stop(&id).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_child_cannot_open_controlling_terminal() {
        let out = run_test_job(
            "cat /dev/tty",
            JobRunConfig {
                description: None,
                timeout: Some(Duration::from_secs(1)),
                shell: ShellSpec::default(),
                cwd: test_cwd(),
                started_at: Instant::now(),
                cancel: None,
                background_on_timeout: false,
                waiting_call: None,
            },
            |_| {},
        )
        .await;

        assert!(!out.timed_out, "child blocked on /dev/tty");
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn shell_child_uses_git_editor_noop_by_default() {
        if !git_available() {
            return;
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path();
        run_git(repo, &["init", "-q", "-b", "main"]);
        run_git(repo, &["config", "user.name", "Smelt Test"]);
        run_git(repo, &["config", "user.email", "smelt@example.invalid"]);
        std::fs::write(repo.join("file.txt"), "base\n").unwrap();
        run_git(repo, &["add", "file.txt"]);
        run_git(repo, &["commit", "-qm", "base"]);

        run_git(repo, &["checkout", "-qb", "feature"]);
        std::fs::write(repo.join("file.txt"), "feature\n").unwrap();
        run_git(repo, &["commit", "-am", "feature"]);

        run_git(repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("file.txt"), "main\n").unwrap();
        run_git(repo, &["commit", "-am", "main"]);

        run_git(repo, &["checkout", "-q", "feature"]);
        let rebase = std::process::Command::new("git")
            .current_dir(repo)
            .args(["rebase", "main"])
            .output()
            .expect("git rebase spawns");
        assert!(!rebase.status.success(), "rebase should stop at a conflict");

        std::fs::write(repo.join("file.txt"), "resolved\n").unwrap();
        run_git(repo, &["add", "file.txt"]);

        let command = format!(
            "EDITOR='sh -c \"echo editor-ran >&2; exit 99\"' VISUAL='sh -c \"echo visual-ran >&2; exit 99\"' git -C {} rebase --continue",
            shell_quote_path(repo)
        );
        let out = run_test_job(
            &command,
            JobRunConfig {
                description: None,
                timeout: Some(Duration::from_secs(5)),
                shell: ShellSpec::default(),
                cwd: test_cwd(),
                started_at: Instant::now(),
                cancel: None,
                background_on_timeout: false,
                waiting_call: None,
            },
            |_| {},
        )
        .await;

        assert!(
            !out.timed_out,
            "git rebase --continue timed out: {}",
            out.content
        );
        assert!(
            !out.is_error,
            "git rebase --continue failed: {}",
            out.content
        );
        assert!(!out.content.contains("editor-ran"));
        assert!(!out.content.contains("visual-ran"));
        let status = run_git(repo, &["status", "--porcelain"]);
        assert_eq!(String::from_utf8_lossy(&status.stdout), "");
    }

    #[tokio::test]
    async fn large_completion_previews_the_existing_background_log() {
        let supervisor = process_group_supervisor();
        let (tx, mut rx) = mpsc::unbounded_channel();
        supervisor.set_completion_sender(tx);
        let id = supervisor
            .spawn_background(
                "i=0; while [ $i -lt 1000 ]; do echo output-line-$i; i=$((i+1)); done",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let path = supervisor.output_path(&id).unwrap();
        let completion = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(completion.output.contains("output-line-500"));
        let preview = completion.into_model_output(&supervisor);
        assert!(preview.len() <= 8 * 1024);
        assert!(preview.contains(&*path.to_string_lossy()));
        assert!(!preview.contains("output-line-500"));
        let log = std::fs::read_to_string(path).unwrap();
        assert!(log.contains("output-line-500"));
        assert!(log.ends_with("process exited with code 0\n"));
    }

    #[tokio::test]
    async fn supervisor_reports_natural_completion_and_keeps_snapshot() {
        let supervisor = process_group_supervisor();
        let (tx, mut rx) = mpsc::unbounded_channel();
        supervisor.set_completion_sender(tx);
        let id = supervisor
            .spawn_background(
                "echo done",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();

        let completion = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completion.id, id);
        assert_eq!(completion.exit_code, Some(0));
        assert_eq!(completion.termination, JobTermination::Exited);

        let snapshot = wait_for_snapshot(&supervisor, &id, |out| !out.running).await;
        assert!(!snapshot.running);
        assert_eq!(snapshot.exit_code, Some(0));
        assert_eq!(snapshot.termination, Some(JobTermination::Exited));
        assert_eq!(completion.output, snapshot.text);
        assert!(snapshot.text.contains("done"));
        assert_eq!(supervisor.running_count(), 0);
    }

    #[tokio::test]
    async fn supervisor_snapshot_preserves_background_unicode_output() {
        let supervisor = process_group_supervisor();
        let id = supervisor
            .spawn_background(
                "printf 'Commande 10551 confirme'; printf '\\314'; sleep 0.01; printf '\\201e.pdf 🇨🇦\\n'",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();

        let snapshot = wait_for_snapshot(&supervisor, &id, |out| !out.running).await;

        assert_eq!(snapshot.text, "Commande 10551 confirme\u{301}e.pdf 🇨🇦");
        assert_eq!(snapshot.exit_code, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_detects_external_process_exit() {
        let supervisor = process_group_supervisor();
        let (tx, mut rx) = mpsc::unbounded_channel();
        supervisor.set_completion_sender(tx);
        let id = supervisor
            .spawn_background(
                "echo ready; sleep 30",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let snapshot = wait_for_snapshot(&supervisor, &id, |out| out.text.contains("ready")).await;
        let pid = snapshot.pid.expect("spawned job has pid");

        // SAFETY: the process-group backend starts the job in a process group
        // whose id matches the shell pid.
        unsafe {
            libc::kill(-(i32::try_from(pid).unwrap()), libc::SIGTERM);
        }

        let completion = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completion.id, id);
        assert_eq!(completion.exit_code, None);
        assert_eq!(completion.termination, JobTermination::Signaled);

        let snapshot = wait_for_snapshot(&supervisor, &id, |out| !out.running).await;
        assert!(!snapshot.running);
        assert_eq!(snapshot.exit_code, None);
        assert_eq!(snapshot.termination, Some(JobTermination::Signaled));
        assert_eq!(supervisor.running_count(), 0);
    }

    #[tokio::test]
    async fn supervisor_stop_kills_job_and_returns_buffered_output() {
        let supervisor = process_group_supervisor();
        let id = supervisor
            .spawn_background(
                "echo started; sleep 30",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let path = supervisor.output_path(&id).unwrap();
        wait_for_snapshot(&supervisor, &id, |out| {
            out.running && std::fs::read_to_string(&path).unwrap() == "started\n"
        })
        .await;

        let output = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, supervisor.stop(&id))
            .await
            .unwrap()
            .unwrap();
        assert!(output.text.contains("started"));
        assert_eq!(output.termination, Some(JobTermination::Stopped));
        assert_eq!(supervisor.running_count(), 0);
        let (running, finished) = supervisor.snapshot_jobs(true);
        assert!(running.is_empty());
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].termination, output.termination);
        assert_eq!(finished[0].exit_code, output.exit_code);
        assert_eq!(finished[0].id, id);
        assert!(!finished[0].running);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn systemd_scope_reports_cgroup_out_of_memory() {
        if !scope::available().await
            || !std::process::Command::new("python3")
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        {
            return;
        }

        let supervisor = JobSupervisor::new(Arc::new(LocalWorkspace::with_memory_limit(
            32 * 1024 * 1024,
        )));
        let id = supervisor
            .spawn_background(
                "python3 -c 'chunks=[]; exec(\"while True:\\n chunks.append(bytearray(4 * 1024 * 1024))\")'",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let snapshot = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            loop {
                let snapshot = supervisor.snapshot_output(&id).unwrap();
                if !snapshot.running {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("memory-limited scope did not finish");

        assert_eq!(snapshot.termination, Some(JobTermination::OutOfMemory));
        assert_eq!(snapshot.exit_code, None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn systemd_scope_preserves_shell_dollar_expansion() {
        if !scope::available().await {
            return;
        }

        let supervisor = supervisor();
        let id = supervisor
            .spawn_background(
                "value=ok; printf '%s:%s' \"$value\" \"$$\"",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let snapshot = wait_for_snapshot(&supervisor, &id, |output| !output.running).await;
        let (value, pid) = snapshot.text.split_once(':').unwrap();

        assert_eq!(value, "ok");
        assert!(pid.parse::<u32>().is_ok(), "unexpected shell pid: {pid:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn systemd_scope_distinguishes_ordinary_sigkill_from_oom() {
        if !scope::available().await {
            return;
        }

        let supervisor = supervisor();
        let id = supervisor
            .spawn_background(
                "kill -KILL $$",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let snapshot = wait_for_snapshot(&supervisor, &id, |output| !output.running).await;

        assert_ne!(snapshot.termination, Some(JobTermination::OutOfMemory));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn systemd_scope_stop_kills_descendant_that_created_a_new_session() {
        if !scope::available().await
            || !std::process::Command::new("setsid")
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("escaped.pid");
        let command = format!(
            "setsid sh -c 'echo $$ > \"$1\"; exec sleep 30' sh {} >/dev/null 2>&1 & wait",
            shell_quote_path(&pid_file)
        );
        let supervisor = supervisor();
        let id = supervisor
            .spawn_background(&command, &ShellSpec::default(), &test_cwd(), Instant::now())
            .await
            .unwrap();
        let escaped_pid = tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = text.trim().parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "escaped descendant did not write its pid: {:?}",
                std::fs::read_to_string(&pid_file)
            )
        });
        assert!(process_exists(escaped_pid));

        supervisor.stop(&id).await.unwrap();
        wait_for_process_exit(escaped_pid).await;
    }

    /// The job runs this test again, as the program that starts the process.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_job_finishes_while_a_detached_process_that_it_started_runs() {
        const PID_FILE: &str = "SMELT_TEST_DETACHED_PID_FILE";
        if let Some(pid_file) = std::env::var_os(PID_FILE) {
            let mut command = tokio::process::Command::from(smelt_process::detached("sleep").await);
            command
                .arg("120")
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let child = command.spawn().unwrap();
            std::fs::write(pid_file, child.id().unwrap().to_string()).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("detached.pid");
        let command = format!(
            "{PID_FILE}={} {} --exact {}",
            shell_quote_path(&pid_file),
            shell_quote_path(&std::env::current_exe().unwrap()),
            "process::jobs::tests::a_job_finishes_while_a_detached_process_that_it_started_runs",
        );
        let supervisor = supervisor();
        let id = supervisor
            .spawn_background(&command, &ShellSpec::default(), &test_cwd(), Instant::now())
            .await
            .unwrap();
        let output = wait_for_snapshot(&supervisor, &id, |output| !output.running).await;
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap_or_else(|_| panic!("nothing started: {}", output.text))
            .parse()
            .unwrap();
        assert!(process_exists(pid));
        // SAFETY: only sends a signal, to the process that this test started.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }

    #[test]
    fn job_elapsed_ms_freezes_at_finished_at() {
        let supervisor = supervisor();
        let started_at = Instant::now() - Duration::from_secs(10);
        {
            let mut map = supervisor.0.jobs.lock().unwrap();
            map.insert(
                "done".into(),
                job_fixture(
                    Vec::new(),
                    true,
                    Some(0),
                    started_at,
                    Some(started_at + Duration::from_secs(3)),
                ),
            );
        }

        let first = supervisor.snapshot_output("done").unwrap().elapsed_ms;
        std::thread::sleep(Duration::from_millis(20));
        let second = supervisor.snapshot_output("done").unwrap().elapsed_ms;

        assert_eq!(first, 3000);
        assert_eq!(second, first);
    }

    // ── JobSupervisor ───────────────────────────────────────────────

    #[test]
    fn supervisor_starts_empty() {
        let supervisor = supervisor();
        assert_eq!(supervisor.running_count(), 0);
        assert!(supervisor.list().is_empty());
    }

    #[test]
    fn job_ids_are_unique() {
        let id1 = new_job_id();
        let id2 = new_job_id();
        assert!(id1.starts_with("proc_"));
        assert!(id2.starts_with("proc_"));
        assert_ne!(id1, id2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_unattended_jobs_run_again_under_the_same_id_and_output_path() {
        let shell = ShellSpec::default();
        let dir = tempfile::tempdir().unwrap();
        let previous = process_group_supervisor();
        for (command, notify) in [("sleep 60", true), ("echo up; sleep 60", false)] {
            previous
                .spawn_background_with_notification(
                    command,
                    None,
                    &shell,
                    dir.path(),
                    Instant::now(),
                    notify,
                )
                .await
                .unwrap();
        }
        let pids: Vec<_> = previous.list().iter().filter_map(|job| job.pid).collect();
        let jobs = previous.unattended();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].command, "echo up; sleep 60");
        previous.clear_and_wait().await;
        assert_eq!(pids.len(), 2);
        assert!(!pids.into_iter().any(process_exists));

        let next = process_group_supervisor();
        next.run_again(jobs[0].clone(), &shell, Instant::now())
            .await
            .unwrap();
        assert_eq!(next.unattended(), jobs);
        assert!(!next.list()[0].awaited);
        next.clear_and_wait().await;
    }

    #[tokio::test]
    async fn supervisor_rejects_jobs_above_the_running_limit() {
        let supervisor = process_group_supervisor();
        let permits = (0..MAX_RUNNING_JOBS)
            .map(|_| {
                Arc::clone(&supervisor.0.running_slots)
                    .try_acquire_owned()
                    .expect("test reserves running slot")
            })
            .collect::<Vec<_>>();

        let error = supervisor
            .spawn_background("true", &ShellSpec::default(), &test_cwd(), Instant::now())
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(error.to_string().contains("shell job limit reached"));
        drop(permits);
    }

    #[test]
    fn completed_job_cache_is_bounded_by_count_and_memory() {
        let supervisor = supervisor();
        let started_at = Instant::now() - Duration::from_secs(1);
        let newest_id = format!("proc_{}", MAX_COMPLETED_JOBS);
        {
            let mut jobs = supervisor.0.jobs.lock().unwrap();
            for index in 0..=MAX_COMPLETED_JOBS {
                let id = format!("proc_{index}");
                let mut job = job_fixture(
                    vec![],
                    true,
                    Some(0),
                    started_at,
                    Some(started_at + Duration::from_millis(index as u64)),
                );
                job.command = "x".repeat(DEFAULT_MAX_BYTES);
                job.output.push_line("y".repeat(DEFAULT_MAX_BYTES));
                jobs.insert(id, job);
            }
            prune_completed_jobs(&mut jobs, &newest_id);

            let retained_bytes = jobs.values().map(Job::retained_memory_bytes).sum::<usize>();
            assert!(jobs.len() <= MAX_COMPLETED_JOBS);
            assert!(retained_bytes <= MAX_COMPLETED_JOB_BYTES);
            assert!(jobs.contains_key(&newest_id));
            assert!(!jobs.contains_key("proc_0"));
        }
    }

    #[test]
    fn supervisor_read_unknown_id_returns_error() {
        let r = supervisor();
        let err = r.snapshot_output("no_such_proc").unwrap_err();
        assert!(err.contains("no_such_proc"));
    }

    #[tokio::test]
    async fn supervisor_stop_unknown_id_returns_error() {
        let r = supervisor();
        let err = r.stop("nope").await.unwrap_err();
        assert!(err.contains("nope"));
    }

    #[test]
    fn supervisor_clear_empties_running_count_and_list() {
        let r = supervisor();
        r.clear();
        assert_eq!(r.running_count(), 0);
        assert!(r.list().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_clear_kills_running_job_immediately() {
        let supervisor = process_group_supervisor();
        let id = supervisor
            .spawn_background(
                "sleep 30",
                &ShellSpec::default(),
                &test_cwd(),
                Instant::now(),
            )
            .await
            .unwrap();
        let pid = supervisor
            .snapshot_output(&id)
            .unwrap()
            .pid
            .expect("spawned job has pid");
        assert_eq!(supervisor.running_count(), 1);

        supervisor.clear();

        assert_eq!(supervisor.running_count(), 0);
        assert!(supervisor.list().is_empty());
        wait_for_process_exit(pid).await;
    }

    #[test]
    fn running_jobs_are_listed_oldest_first() {
        // Insert synthetic entries directly via the lock so we don't spawn real children.
        let r = supervisor();
        {
            let mut map = r.0.jobs.lock().unwrap();
            let now = Instant::now();
            for (id, age) in [("proc_a", 2), ("proc_b", 3), ("proc_c", 1)] {
                let started_at = now - Duration::from_secs(age);
                map.insert(
                    id.into(),
                    job_fixture(Vec::new(), false, None, started_at, None),
                );
            }
        }
        let infos = r.list();
        let ids: Vec<&str> = infos.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["proc_b", "proc_a", "proc_c"]);
        assert_eq!(r.running_count(), 3);
    }

    #[test]
    fn job_list_filters_out_finished_entries() {
        let r = supervisor();
        {
            let mut map = r.0.jobs.lock().unwrap();
            map.insert(
                "live".into(),
                job_fixture(Vec::new(), false, None, Instant::now(), None),
            );
            map.insert(
                "dead".into(),
                job_fixture(Vec::new(), true, Some(0), Instant::now(), None),
            );
        }
        let listing = r.list();
        let ids: Vec<&str> = listing.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["live"]);
        assert_eq!(r.running_count(), 1);
    }
}
