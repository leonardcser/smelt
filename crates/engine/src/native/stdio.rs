//! An agent subprocess that speaks newline-delimited JSON on stdio.

use serde_json::Value;
use std::process::Stdio as Pipe;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// How much of the agent's stderr is kept to explain an unexpected exit.
const STDERR_TAIL_BYTES: usize = 4096;
const STDERR_TAIL_LINES: usize = 8;

pub(crate) struct Stdio {
    /// The agent's name in messages, such as "Claude Code".
    name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    frame: Vec<u8>,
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
    /// Starts `command` in a process group of its own, with piped stdio.
    pub(crate) fn spawn(name: &str, mut command: Command) -> Result<Self, std::io::Error> {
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
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| unavailable("stdout"))?);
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
            name: name.into(),
            pid: child.id(),
            child,
            stdin: Some(stdin),
            stdout,
            frame: Vec::new(),
            stderr,
            stderr_tail,
        })
    }

    pub(crate) async fn write(&mut self, message: &Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let name = &self.name;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| format!("{name} control channel is closed"))?;
        tokio::time::timeout(Duration::from_secs(30), stdin.write_all(&bytes))
            .await
            .map_err(|_| format!("{name} stopped reading its control channel"))?
            .map_err(|e| format!("{name} control write failed: {e}"))
    }

    /// The next JSON frame, or `None` once the agent closed its output.
    /// Cancel safe: a partial frame stays buffered for the next call.
    pub(crate) async fn read(&mut self) -> Result<Option<Value>, String> {
        loop {
            let name = &self.name;
            let available = self
                .stdout
                .fill_buf()
                .await
                .map_err(|e| format!("{name} output read failed: {e}"))?;
            if available.is_empty() {
                if self.frame.is_empty() {
                    return Ok(None);
                }
                return Err(format!("{name} exited with an incomplete output frame"));
            }
            let end = available.iter().position(|b| *b == b'\n');
            let n = end.map_or(available.len(), |end| end + 1);
            if self.frame.len().saturating_add(n) > MAX_FRAME_BYTES {
                return Err(format!("{name} output frame exceeds 16 MiB"));
            }
            self.frame.extend_from_slice(&available[..n]);
            self.stdout.consume(n);
            if end.is_none() {
                continue;
            }
            let frame = std::mem::take(&mut self.frame);
            // Agents may print diagnostic lines on stdout. Skip them without
            // exposing their contents in logs.
            if frame.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
                continue;
            }
            return serde_json::from_slice(&frame)
                .map(Some)
                .map_err(|_| format!("{name} returned invalid JSON on its control channel"));
        }
    }

    /// Describes an exit that closed the output channel: `what`, then how the
    /// process ended and the last lines it wrote to stderr, or `hint` without any.
    pub(crate) async fn exited(&mut self, what: &str, hint: &str) -> String {
        let status = tokio::time::timeout(Duration::from_secs(1), self.child.wait()).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.stderr).await;
        let mut message = match status {
            Ok(Ok(status)) => format!("{what} ({status})."),
            _ => format!("{what}."),
        };
        let lines = self.stderr_lines();
        if lines.is_empty() {
            if !hint.is_empty() {
                message.push(' ');
                message.push_str(hint);
            }
        } else {
            message.push_str(&format!(" {} stderr:", self.name));
            for line in &lines {
                message.push('\n');
                message.push_str(line);
            }
        }
        message
    }

    /// The last lines the agent wrote to stderr, with credentials masked.
    pub(crate) fn stderr_lines(&self) -> Vec<String> {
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

    pub(crate) async fn close(&mut self) {
        // End stdin first, then bound shutdown. kill_on_drop also covers unwinding.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.shutdown().await;
            drop(stdin);
        }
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

impl Drop for Stdio {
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
