//! Long-lived child processes with streamed pipes. The owner writes stdin
//! whenever it wants and receives stdout and stderr as they arrive, then one
//! exit event. Dropping the handle closes stdin and kills the process group.

use smelt_tools::workspace::{ProcessSpec, Workspace};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// How long a killed child has between SIGTERM and SIGKILL, and how long
/// output can trail the exit of the child.
const GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEvent {
    /// Output bytes as read, in order.
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// Always the last event.
    Exit(ChildExit),
}

/// `code` when the child exited, `signal` when a signal ended it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChildExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

// Keep the writer nonblocking for Lua, bounded by both bytes and messages.
const STDIN_BYTES: usize = 32 * 1024 * 1024;
const STDIN_MESSAGES: usize = 256;
type Write = (Vec<u8>, OwnedSemaphorePermit);

pub struct ChildProcess {
    pid: Option<u32>,
    stdin: Option<mpsc::Sender<Write>>,
    capacity: Arc<Semaphore>,
    /// Starts the SIGKILL escalation.
    kill: CancellationToken,
}

impl ChildProcess {
    /// Start a workspace task. The two output pipes run concurrently, each
    /// preserving byte order. The exit event follows both.
    pub fn spawn<F: std::future::Future<Output = ()> + Send + 'static>(
        workspace: &dyn Workspace,
        spec: ProcessSpec,
        on_event: impl Fn(ChildEvent) -> F + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let (mut child, mut stdin) = workspace.spawn_piped(spec)?;
        let pid = child.pid();
        let on_event = Arc::new(on_event);

        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Write>(STDIN_MESSAGES);
        tokio::spawn(async move {
            while let Some((bytes, _permit)) = stdin_rx.recv().await {
                if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                    return;
                }
            }
        });

        let mut stdout = tokio::spawn(forward(
            child.take_stdout().expect("stdout piped"),
            Arc::clone(&on_event),
            ChildEvent::Stdout,
        ));
        let mut stderr = tokio::spawn(forward(
            child.take_stderr().expect("stderr piped"),
            Arc::clone(&on_event),
            ChildEvent::Stderr,
        ));

        let kill = CancellationToken::new();
        let killed = kill.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                () = killed.cancelled() => {
                    child.terminate().await;
                    match tokio::time::timeout(GRACE, child.wait()).await {
                        Ok(status) => status,
                        Err(_) => {
                            child.terminator().terminate();
                            child.wait().await
                        }
                    }
                }
            };
            let exit = ChildExit {
                code: status.ok().flatten(),
                signal: child.exit_signal(),
            };
            // A descendant that keeps a pipe open does not hold the exit back.
            let drained = tokio::time::timeout(GRACE, async {
                let _ = (&mut stdout).await;
                let _ = (&mut stderr).await;
            })
            .await;
            if drained.is_err() {
                stdout.abort();
                stderr.abort();
            }
            on_event(ChildEvent::Exit(exit)).await;
        });

        Ok(Self {
            pid,
            stdin: Some(stdin_tx),
            capacity: Arc::new(Semaphore::new(STDIN_BYTES)),
            kill,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Reserve space for the entire write before copying any bytes.
    pub fn write(&self, bytes: &[u8]) -> Result<(), &'static str> {
        const FULL: &str = "stdin queue is full";
        const CLOSED: &str = "stdin is closed";
        let slot = self
            .stdin
            .as_ref()
            .ok_or(CLOSED)?
            .try_reserve()
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => FULL,
                mpsc::error::TrySendError::Closed(_) => CLOSED,
            })?;
        let size = u32::try_from(bytes.len()).map_err(|_| FULL)?;
        let permit = self
            .capacity
            .clone()
            .try_acquire_many_owned(size)
            .map_err(|_| FULL)?;
        slot.send((bytes.to_vec(), permit));
        Ok(())
    }

    /// Close stdin once the queued writes are written.
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// SIGTERM the process group, then SIGKILL it after a grace period. The
    /// exit event follows.
    pub fn kill(&self) {
        self.kill.cancel();
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn forward<F: std::future::Future<Output = ()>>(
    mut reader: impl AsyncRead + Unpin,
    on_event: Arc<impl Fn(ChildEvent) -> F>,
    event: fn(Vec<u8>) -> ChildEvent,
) {
    let mut buf = vec![0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => on_event(event(buf[..n].to_vec())).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_tools::workspace::{LocalWorkspace, ProcessKind};
    use std::sync::Mutex;

    fn collect() -> (
        Arc<Mutex<Vec<ChildEvent>>>,
        impl Fn(ChildEvent) + Send + Sync + 'static,
    ) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        (events, move |event| sink.lock().unwrap().push(event))
    }

    async fn wait_exit(events: &Arc<Mutex<Vec<ChildEvent>>>) -> ChildExit {
        for _ in 0..500 {
            if let Some(ChildEvent::Exit(exit)) = events.lock().unwrap().last() {
                return *exit;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("child did not exit");
    }

    fn stdout_of(events: &Arc<Mutex<Vec<ChildEvent>>>) -> Vec<u8> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                ChildEvent::Stdout(bytes) => Some(bytes.as_slice()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect()
    }

    fn spawn_sh(
        script: &str,
        on_event: impl Fn(ChildEvent) + Send + Sync + 'static,
    ) -> ChildProcess {
        let mut spec = ProcessSpec::new("sh", std::env::temp_dir(), ProcessKind::Task);
        spec.args = vec!["-c".into(), script.into()];
        ChildProcess::spawn(&LocalWorkspace::new(), spec, move |event| {
            on_event(event);
            std::future::ready(())
        })
        .expect("spawn sh")
    }

    #[tokio::test]
    async fn echoes_stdin_until_it_closes() {
        let (events, sink) = collect();
        let mut child = spawn_sh("cat", sink);
        child.write(b"one ").unwrap();
        child.write("två\n".as_bytes()).unwrap();
        child.close_stdin();
        assert_eq!(child.write(b"late"), Err("stdin is closed"));
        let exit = wait_exit(&events).await;
        assert_eq!(
            exit,
            ChildExit {
                code: Some(0),
                signal: None
            }
        );
        assert_eq!(stdout_of(&events), "one två\n".as_bytes());
    }

    #[tokio::test]
    async fn full_stdin_rejects_whole_writes_then_recovers() {
        let (events, sink) = collect();
        let mut child = spawn_sh("cat", sink);
        child.capacity = Arc::new(Semaphore::new(4));
        assert_eq!(child.write(b"large"), Err("stdin queue is full"));
        child.write(b"fits").unwrap();
        assert_eq!(child.write(b"x"), Err("stdin queue is full"));
        child.close_stdin();
        wait_exit(&events).await;
        assert_eq!(stdout_of(&events), b"fits");
    }

    #[tokio::test]
    async fn reports_stderr_and_exit_code() {
        let (events, sink) = collect();
        let _child = spawn_sh("echo oops >&2; exit 3", sink);
        let exit = wait_exit(&events).await;
        assert_eq!(exit.code, Some(3));
        assert!(events
            .lock()
            .unwrap()
            .contains(&ChildEvent::Stderr(b"oops\n".to_vec())));
    }

    #[tokio::test]
    async fn passes_output_bytes_through_unchanged() {
        let (events, sink) = collect();
        let _child = spawn_sh(r"printf '\303'; sleep 0.1; printf '\251\377'", sink);
        wait_exit(&events).await;
        assert_eq!(stdout_of(&events), b"\xc3\xa9\xff");
    }

    #[tokio::test]
    async fn kill_ends_the_child_with_a_signal() {
        let (events, sink) = collect();
        let child = spawn_sh("sleep 30", sink);
        child.kill();
        let exit = wait_exit(&events).await;
        assert_eq!(exit.code, None);
        assert!(exit.signal.is_some());
    }

    #[tokio::test]
    async fn dropping_the_handle_kills_the_child() {
        let (events, sink) = collect();
        drop(spawn_sh("sleep 30", sink));
        assert!(wait_exit(&events).await.signal.is_some());
    }

    #[tokio::test]
    async fn missing_program_fails_to_spawn() {
        let result = ChildProcess::spawn(
            &LocalWorkspace::new(),
            ProcessSpec::new(
                "smelt-test-no-such-program",
                std::env::temp_dir(),
                ProcessKind::Task,
            ),
            |_| async {},
        );
        assert!(result.is_err());
    }
}
