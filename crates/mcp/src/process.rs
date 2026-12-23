//! Local MCP server processes: spawning, their stdio, and cleanup.

use std::future::Future;
use std::time::Duration;

use crate::unicode::repair_json;
use process_wrap::tokio::{ChildWrapper, CommandWrap, CommandWrapper};
use smelt_jsonrpc::ndjson::MAX_FRAME_BYTES;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

/// How long a closing server may take to exit before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// Result-bearing completion for the asynchronous child cleanup.
#[derive(Clone, Debug)]
pub(crate) struct ProcessCleanup {
    state: watch::Sender<ProcessCleanupState>,
}

#[derive(Clone, Debug)]
enum ProcessCleanupState {
    Pending,
    Finished(Result<(), ProcessCleanupFailure>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProcessCleanupFailure {
    pub(crate) kind: std::io::ErrorKind,
    message: String,
}

impl std::fmt::Display for ProcessCleanupFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl ProcessCleanup {
    fn new() -> Self {
        let (state, _) = watch::channel(ProcessCleanupState::Pending);
        Self { state }
    }

    fn finish<T>(&self, result: &std::io::Result<T>) {
        let result = result
            .as_ref()
            .map(|_| ())
            .map_err(|error| ProcessCleanupFailure {
                kind: error.kind(),
                message: error.to_string(),
            });
        self.state.send_if_modified(|state| {
            if matches!(state, ProcessCleanupState::Pending) {
                *state = ProcessCleanupState::Finished(result);
                true
            } else {
                false
            }
        });
    }

    fn fail(&self, error: std::io::Error) {
        self.finish::<()>(&Err(error));
    }

    pub(crate) async fn wait(&self) -> Result<(), ProcessCleanupFailure> {
        let mut state = self.state.subscribe();
        loop {
            if let ProcessCleanupState::Finished(result) = state.borrow_and_update().clone() {
                return result;
            }
            if state.changed().await.is_err() {
                return Err(ProcessCleanupFailure {
                    kind: std::io::ErrorKind::BrokenPipe,
                    message: "MCP process cleanup completion channel closed".into(),
                });
            }
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn is_finished(&self) -> bool {
        matches!(*self.state.borrow(), ProcessCleanupState::Finished(_))
    }
}

#[derive(Debug)]
struct TrackProcessCleanup(ProcessCleanup);

impl CommandWrapper for TrackProcessCleanup {
    fn wrap_child(
        &mut self,
        child: Box<dyn ChildWrapper>,
        _command: &CommandWrap,
    ) -> std::io::Result<Box<dyn ChildWrapper>> {
        Ok(Box::new(TrackedProcess {
            child,
            cleanup: self.0.clone(),
        }))
    }
}

#[derive(Debug)]
struct TrackedProcess {
    child: Box<dyn ChildWrapper>,
    cleanup: ProcessCleanup,
}

impl ChildWrapper for TrackedProcess {
    fn inner(&self) -> &dyn ChildWrapper {
        self.child.inner()
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self.child.inner_mut()
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        let Self { child, cleanup } = *self;
        cleanup.fail(std::io::Error::other(
            "MCP child ownership escaped before cleanup completed",
        ));
        child.into_inner()
    }

    fn kill(&mut self) -> Box<dyn Future<Output = std::io::Result<()>> + Send + '_> {
        let kill_result = self.child.start_kill();
        let wait = self.child.wait();
        let cleanup = self.cleanup.clone();
        Box::new(async move {
            let result = match (wait.await, kill_result) {
                (Ok(_), _) => Ok(()),
                (Err(wait_error), Ok(())) => Err(wait_error),
                (Err(wait_error), Err(kill_error)) => Err(std::io::Error::new(
                    wait_error.kind(),
                    format!(
                        "failed to kill MCP child ({kill_error}) and wait for it ({wait_error})"
                    ),
                )),
            };
            cleanup.finish(&result);
            result
        })
    }

    fn start_kill(&mut self) -> std::io::Result<()> {
        self.child.start_kill()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let result = self.child.try_wait();
        if matches!(result, Ok(Some(_))) {
            self.cleanup.finish(&result);
        }
        result
    }

    fn wait(
        &mut self,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = std::io::Result<std::process::ExitStatus>> + Send + '_>,
    > {
        let cleanup = self.cleanup.clone();
        let wait = self.child.wait();
        Box::pin(async move {
            let result = wait.await;
            cleanup.finish(&result);
            result
        })
    }

    #[cfg(unix)]
    fn signal(&self, signal: i32) -> std::io::Result<()> {
        self.child.signal(signal)
    }
}

/// A local MCP server process. A task owns the child, so a server that exits
/// on its own is reaped at once. Dropping this kills the server.
pub(crate) struct LocalProcess {
    /// Sending lets the server exit before it is killed; dropping kills it.
    stop: oneshot::Sender<()>,
    watcher: JoinHandle<()>,
}

impl LocalProcess {
    fn watch(mut child: Box<dyn ChildWrapper>) -> Self {
        let (stop, stopped) = oneshot::channel();
        let watcher = tokio::spawn(async move {
            let graceful = tokio::select! {
                _ = child.wait() => return,
                graceful = stopped => graceful.is_ok(),
            };
            if !graceful
                || tokio::time::timeout(EXIT_GRACE, child.wait())
                    .await
                    .is_err()
            {
                let _ = Box::into_pin(child.kill()).await;
            }
        });
        Self { stop, watcher }
    }

    /// Let a server whose input has ended exit, then kill it if it lingers.
    /// [`ProcessCleanup`] records how that went.
    pub(crate) async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.watcher.await;
    }
}

/// A started local server and the pipes to talk to it.
pub(crate) struct Spawned {
    pub(crate) process: LocalProcess,
    pub(crate) cleanup: ProcessCleanup,
    /// The server's output, with every line made valid Unicode.
    pub(crate) stdout: DuplexStream,
    pub(crate) stdin: ChildStdin,
}

pub(crate) fn spawn_local_process(command: Command) -> std::io::Result<Spawned> {
    let cleanup = ProcessCleanup::new();
    let mut command: CommandWrap = command.into();
    command
        .command_mut()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    command.wrap(process_wrap::tokio::JobObject);
    command.wrap(TrackProcessCleanup(cleanup.clone()));

    let mut child = command.spawn()?;
    let (stdin, stdout) = match (
        child.inner_mut().stdin().take(),
        child.inner_mut().stdout().take(),
    ) {
        (Some(stdin), Some(stdout)) => (stdin, stdout),
        _ => {
            tokio::spawn(async move {
                let _ = Box::into_pin(child.kill()).await;
            });
            return Err(std::io::Error::other("MCP child has no piped stdio"));
        }
    };
    Ok(Spawned {
        process: LocalProcess::watch(child),
        cleanup,
        stdout: repaired_lines(stdout),
        stdin,
    })
}

/// The server's stdout with every line made valid Unicode (see `repair_json`).
fn repaired_lines(stdout: ChildStdout) -> DuplexStream {
    let (reader, mut writer) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            // A longer line is passed on in pieces; the frame reader drops it.
            let limit = MAX_FRAME_BYTES as u64;
            match (&mut stdout).take(limit).read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if writer.write_all(&repair_json(&line)).await.is_err() {
                break;
            }
        }
    });
    reader
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn process_cleanup_preserves_failure_result() {
        let cleanup = ProcessCleanup::new();
        cleanup.fail(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "cannot reap child",
        ));

        let error = cleanup.wait().await.expect_err("cleanup failure");
        assert_eq!(error.kind, std::io::ErrorKind::PermissionDenied);
        assert_eq!(error.message, "cannot reap child");
    }
}
