//! An agent subprocess that speaks newline-delimited JSON on stdio.

use serde_json::Value;
use std::process::Stdio as Pipe;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::process::{Child, Command};

use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};

/// How much of the agent's stderr is kept to explain an unexpected exit.
const STDERR_TAIL_BYTES: usize = 4096;
const STDERR_TAIL_LINES: usize = 8;

/// Connects agent sessions to their agent in place of spawning its process.
/// Production leaves it unset; deterministic harnesses answer the agent's
/// side in-process.
pub trait AgentLauncher: Send + Sync {
    /// The stdio of the agent `command` would start.
    fn launch(&self, command: &Command) -> std::io::Result<AgentPipes>;
}

/// An agent's stdio: smelt writes frames to `stdin` and reads them from `stdout`.
pub struct AgentPipes {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
}

pub(crate) struct Stdio {
    reader: FrameReader<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    writer: FrameWriter<Box<dyn AsyncWrite + Send + Unpin>>,
    /// The process behind the pipes, unless a launcher connected them.
    process: Option<Process>,
}

struct Process {
    child: Child,
    stderr: tokio::task::JoinHandle<()>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    pid: Option<u32>,
}

/// A command for an agent `program` that never inherits an outer smelt
/// instance's control identity. The session's own goes in its environment.
pub(crate) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for key in protocol::event::CONTROL_ENV_KEYS {
        command.env_remove(key);
    }
    command
}

impl Stdio {
    /// Starts the agent `command` runs: through `launcher` when there is
    /// one, and otherwise as a process.
    pub(crate) fn launch(
        name: &str,
        command: Command,
        launcher: Option<&dyn AgentLauncher>,
    ) -> Result<Self, std::io::Error> {
        let Some(launcher) = launcher else {
            return Self::spawn(name, command);
        };
        let pipes = launcher.launch(&command)?;
        Ok(Self {
            reader: FrameReader::agent(name, BufReader::new(pipes.stdout)),
            writer: FrameWriter::agent(name, pipes.stdin),
            process: None,
        })
    }

    /// Starts `command` in a process group of its own, with piped stdio.
    fn spawn(name: &str, mut command: Command) -> Result<Self, std::io::Error> {
        command
            .stdin(Pipe::piped())
            .stdout(Pipe::piped())
            .stderr(Pipe::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        let mut child = command.spawn()?;
        let unavailable =
            |what: &str| std::io::Error::other(format!("{name} {what} is unavailable"));
        let stdin = child.stdin.take().ok_or_else(|| unavailable("stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| unavailable("stdout"))?;
        let mut stderr = child.stderr.take().ok_or_else(|| unavailable("stderr"))?;
        // Drain all stderr, keeping only a bounded tail to explain an exit.
        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let tail = stderr_tail.clone();
        let stderr = tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut buffer).await {
                if n == 0 {
                    break;
                }
                let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend_from_slice(&buffer[..n]);
                let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                tail.drain(..excess);
            }
        });
        Ok(Self {
            reader: FrameReader::agent(name, BufReader::new(Box::new(stdout))),
            writer: FrameWriter::agent(name, Box::new(stdin)),
            process: Some(Process {
                pid: child.id(),
                child,
                stderr,
                stderr_tail,
            }),
        })
    }

    pub(crate) async fn write(&mut self, message: &Value) -> Result<(), String> {
        self.writer.write(message).await
    }

    /// The next JSON frame, or `None` once the agent closed its output.
    /// Cancel safe: a partial frame stays buffered for the next call.
    pub(crate) async fn read(&mut self) -> Result<Option<Value>, String> {
        match self.reader.read().await? {
            Some(Frame::Json(frame)) => Ok(Some(frame)),
            Some(Frame::Malformed) => Err(format!(
                "{} returned invalid JSON on its control channel",
                self.reader.name()
            )),
            None => Ok(None),
        }
    }

    /// Describes an exit that closed the output channel: `what`, then how the
    /// process ended and the last lines it wrote to stderr, or `hint` without any.
    pub(crate) async fn exited(&mut self, what: &str, hint: &str) -> String {
        let (status, lines) = match &mut self.process {
            Some(process) => {
                let status =
                    tokio::time::timeout(Duration::from_secs(1), process.child.wait()).await;
                let _ = tokio::time::timeout(Duration::from_secs(1), &mut process.stderr).await;
                (status.ok().and_then(Result::ok), process.stderr_lines())
            }
            None => (None, Vec::new()),
        };
        let mut message = match status {
            Some(status) => format!("{what} ({status})."),
            None => format!("{what}."),
        };
        if lines.is_empty() {
            if !hint.is_empty() {
                message.push(' ');
                message.push_str(hint);
            }
        } else {
            message.push_str(&format!(" {} stderr:", self.reader.name()));
            for line in &lines {
                message.push('\n');
                message.push_str(line);
            }
        }
        message
    }

    pub(crate) async fn close(&mut self) {
        // End stdin first, then bound shutdown. kill_on_drop also covers unwinding.
        self.writer.close().await;
        if let Some(process) = &mut self.process {
            process.close().await;
        }
    }
}

impl Process {
    /// The last lines the agent wrote to stderr, with credentials masked.
    fn stderr_lines(&self) -> Vec<String> {
        let tail = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
        let tail = String::from_utf8_lossy(&tail);
        let lines: Vec<_> = tail
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..]
            .iter()
            .map(|line| redact(line))
            .collect()
    }

    async fn close(&mut self) {
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            self.kill_group();
            let _ = self.child.kill().await;
        }
        self.kill_group();
        self.pid = None;
        self.stderr.abort();
    }

    fn kill_group(&self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // This process group was created exclusively for this child at spawn.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_group();
        self.stderr.abort();
    }
}

/// Masks anything that looks like a credential, since stderr reaches the
/// transcript and logs.
fn redact(line: &str) -> String {
    let mut redacted = Vec::new();
    let mut bearer = false;
    for word in line.split(' ') {
        let secret = bearer || word.contains("sk-ant-") || word.starts_with("AIza");
        bearer = word.eq_ignore_ascii_case("bearer");
        redacted.push(if secret { "[redacted]" } else { word });
    }
    redacted.join(" ")
}
