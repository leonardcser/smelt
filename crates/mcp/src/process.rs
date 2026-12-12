//! Local MCP server processes: spawning, the stdio transport, and cleanup.

use std::borrow::Cow;
use std::future::Future;
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap, CommandWrapper};
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::async_rw::{AsyncRwTransport, DEFAULT_MAX_LINE_LENGTH};
use rmcp::transport::Transport;
use rmcp::RoleClient;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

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

/// A local MCP server speaking JSON-RPC over its stdin and stdout.
pub(crate) struct LocalProcess {
    child: Option<Box<dyn ChildWrapper>>,
    transport: AsyncRwTransport<RoleClient, DuplexStream, ChildStdin>,
}

impl LocalProcess {
    /// Close the server's stdin and let it exit, then kill it if it lingers.
    async fn shutdown(&mut self) -> std::io::Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let closed = self.transport.close().await;
        let ended = match tokio::time::timeout(EXIT_GRACE, child.wait()).await {
            Ok(exited) => exited.map(drop),
            Err(_) => Box::into_pin(child.kill()).await,
        };
        closed.and(ended)
    }
}

impl Drop for LocalProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            tokio::spawn(async move {
                let _ = Box::into_pin(child.kill()).await;
            });
        }
    }
}

impl Transport<RoleClient> for LocalProcess {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.shutdown()
    }
}

pub(crate) fn spawn_local_process(
    command: Command,
) -> std::io::Result<(LocalProcess, ProcessCleanup)> {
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
    let process = LocalProcess {
        child: Some(child),
        transport: AsyncRwTransport::new_client(repaired_lines(stdout), stdin),
    };
    Ok((process, cleanup))
}

/// The server's stdout with every line made valid Unicode (see `repair_line`).
fn repaired_lines(stdout: ChildStdout) -> DuplexStream {
    let (reader, mut writer) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            // A longer line is passed on in pieces; the transport drops it.
            let limit = DEFAULT_MAX_LINE_LENGTH as u64;
            match (&mut stdout).take(limit).read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if writer.write_all(&repair_line(&line)).await.is_err() {
                break;
            }
        }
    });
    reader
}

/// Make one JSON line valid Unicode. Invalid UTF-8 and unpaired surrogate
/// escapes (`"\ud83d"` alone, as a server that cuts strings by UTF-16 units
/// sends) become U+FFFD. A strict parser rejects either, which would drop the
/// whole message and leave its request waiting until it times out.
fn repair_line(line: &[u8]) -> Cow<'_, [u8]> {
    let text = String::from_utf8_lossy(line);
    let bytes = text.as_bytes();
    let lone = lone_surrogate_escapes(bytes);
    if lone.is_empty() {
        return match text {
            Cow::Borrowed(_) => Cow::Borrowed(line),
            Cow::Owned(text) => Cow::Owned(text.into_bytes()),
        };
    }
    let mut repaired = Vec::with_capacity(bytes.len());
    let mut copied = 0;
    for at in lone {
        repaired.extend_from_slice(&bytes[copied..at]);
        repaired.extend_from_slice(br"\ufffd");
        copied = at + 6;
    }
    repaired.extend_from_slice(&bytes[copied..]);
    Cow::Owned(repaired)
}

/// Byte offsets of the `\uXXXX` escapes that are half of a surrogate pair
/// without the other half.
fn lone_surrogate_escapes(bytes: &[u8]) -> Vec<usize> {
    let mut lone = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        match utf16_escape(bytes, at) {
            Some(0xD800..=0xDBFF)
                if matches!(utf16_escape(bytes, at + 6), Some(0xDC00..=0xDFFF)) =>
            {
                at += 12;
            }
            Some(0xD800..=0xDFFF) => {
                lone.push(at);
                at += 6;
            }
            Some(_) => at += 6,
            // Any other escape: skip the backslash and the character it escapes.
            None => at += 2,
        }
    }
    lone
}

/// The code unit of the `\uXXXX` escape at `at`, if there is one.
fn utf16_escape(bytes: &[u8], at: usize) -> Option<u16> {
    let escape = bytes.get(at..at + 6)?;
    if !escape.starts_with(br"\u") || !escape[2..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(&escape[2..]).ok()?, 16).ok()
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

    fn repaired(line: &str) -> String {
        String::from_utf8(repair_line(line.as_bytes()).into_owned()).unwrap()
    }

    #[test]
    fn lone_surrogate_escapes_become_replacement_characters() {
        assert_eq!(repaired(r#"{"t":"a \ud83d b"}"#), r#"{"t":"a \ufffd b"}"#);
        assert_eq!(
            repaired(r#"{"t":"\uDE00\ud83d"}"#),
            r#"{"t":"\ufffd\ufffd"}"#
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&repaired(r#"{"t":"x \ud83d"}"#)).unwrap();
        assert_eq!(parsed["t"], "x \u{fffd}");
    }

    #[test]
    fn valid_escapes_pass_unchanged() {
        for line in [
            r#"{"t":"😀 é \n"}"#,
            r#"{"t":"\\ud83d"}"#,
            r#"{"t":"\\😀"}"#,
        ] {
            assert!(
                matches!(repair_line(line.as_bytes()), Cow::Borrowed(_)),
                "{line}"
            );
        }
    }

    #[test]
    fn invalid_utf8_becomes_replacement_characters() {
        assert_eq!(
            &*repair_line(b"{\"t\":\"a\xff\"}"),
            "{\"t\":\"a\u{fffd}\"}".as_bytes()
        );
    }
}
