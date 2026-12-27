//! Process execution and shell job supervision, over a [`Workspace`].
//!
//! `run_async` serves small subprocesses that need separate stdout, stderr,
//! and stdin. [`JobSupervisor`] runs shell jobs.

mod jobs;

pub use jobs::{
    with_ending, BackgroundJobState, JobCompletion, JobInfo, JobOutput, JobRunConfig, JobRunOutput,
    JobSupervisor, OutputFollower, ShellSpec, UnattendedJob, LIVE_OUTPUT_TRUNCATION_NOTICE,
};

use crate::output_limit::{limit_text_tail_with_max_bytes, DEFAULT_MAX_BYTES, TRUNCATION_NOTICE};
use crate::workspace::{ProcessKind, ProcessOutput, ProcessSpec, Workspace};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio_util::sync::CancellationToken;

/// Quote `argv` into one POSIX shell command line, or `None` when an
/// argument contains a NUL byte and cannot be quoted.
pub fn shell_join<S: AsRef<str>>(argv: &[S]) -> Option<String> {
    shlex::try_join(argv.iter().map(AsRef::as_ref)).ok()
}

pub const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const OVERSIZED_GRAPHEME_NOTICE: &str =
    "[process output truncated; oversized grapheme and following text discarded]";

/// Defaults: 30s timeout, inherit env, no stdin, capture stdout+stderr.
#[derive(Debug, Clone)]
pub struct Options {
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub timeout: Option<Duration>,
    pub stdin: Option<String>,
    pub max_output_bytes: Option<usize>,
    pub sandbox: Option<smelt_sandbox::Policy>,
}

#[derive(Debug, Clone)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
}

/// Drain both pipes concurrently while a foreground task runs. The caller
/// chooses how to consume each stream. Dropping the future stops the task.
pub async fn run_task<Out, Err, T, U>(
    workspace: &dyn Workspace,
    spec: ProcessSpec,
    stdout: impl FnOnce(ProcessOutput) -> Out,
    stderr: impl FnOnce(ProcessOutput) -> Err,
) -> io::Result<(Option<i32>, T, U)>
where
    Out: std::future::Future<Output = io::Result<T>>,
    Err: std::future::Future<Output = io::Result<U>>,
{
    if spec.kind != ProcessKind::Task {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "background jobs need a supervisor",
        ));
    }
    let mut process = workspace.spawn(spec).await?;
    let out = stdout(process.take_stdout().expect("stdout piped"));
    let err = stderr(process.take_stderr().expect("stderr piped"));
    tokio::try_join!(process.wait(), out, err)
}

/// Run `cmd` with `args` in `workspace` and wait for it, honoring `cancel`.
/// Cancelling, or the timeout, ends the process and all it started; the
/// future resolves with `RunOutcome::Cancelled` once it is gone. Dropping
/// the future ends it too. Stdout and stderr are read concurrently so the
/// child can't deadlock on a full pipe.
pub async fn run_async(
    workspace: &dyn Workspace,
    cmd: &str,
    args: &[String],
    opts: &Options,
    cancel: CancellationToken,
) -> io::Result<RunOutcome> {
    let mut process = workspace
        .spawn(ProcessSpec {
            program: cmd.to_string(),
            args: args.to_vec(),
            cwd: opts.cwd.clone(),
            env: opts.env.clone(),
            stdin: opts.stdin.clone().map(String::into_bytes),
            sandbox: opts.sandbox.clone(),
            kind: ProcessKind::Task,
        })
        .await?;

    let mut stdout = process.take_stdout().expect("stdout piped");
    let mut stderr = process.take_stderr().expect("stderr piped");
    let max_output_bytes = opts
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_BYTES)
        .min(MAX_OUTPUT_BYTES);
    let stdout_task =
        tokio::spawn(async move { read_output_tail(&mut stdout, max_output_bytes).await });
    let stderr_task =
        tokio::spawn(async move { read_output_tail(&mut stderr, max_output_bytes).await });

    let timeout = opts.timeout.unwrap_or(Duration::from_secs(30));
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            process.terminate().await;
            let _ = process.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            Ok(RunOutcome::Cancelled)
        }
        _ = &mut deadline => {
            process.terminate().await;
            let _ = process.wait().await;
            let stdout_buf = stdout_task.await.unwrap_or_default();
            let stderr_buf = stderr_task.await.unwrap_or_default();
            let stderr_msg = if stderr_buf.is_empty() {
                format!("process timed out after {}s", timeout.as_secs())
            } else {
                stderr_buf
            };
            Ok(RunOutcome::Done(Output {
                stdout: stdout_buf,
                stderr: stderr_msg,
                exit_code: -1,
                timed_out: true,
            }))
        }
        exit_code = process.wait() => {
            let stdout_buf = stdout_task.await.unwrap_or_default();
            let stderr_buf = stderr_task.await.unwrap_or_default();
            Ok(RunOutcome::Done(Output {
                stdout: stdout_buf,
                stderr: stderr_buf,
                exit_code: exit_code?.unwrap_or(-1),
                timed_out: false,
            }))
        }
    }
}

async fn read_output_tail<R>(reader: &mut R, max_bytes: usize) -> String
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut retained = String::new();
    let mut pending_utf8 = Vec::with_capacity(4);
    let mut total_bytes = 0usize;
    let mut retaining = true;
    let mut buf = [0u8; 8192];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        total_bytes = total_bytes.saturating_add(n);
        if retaining {
            append_utf8_lossy(&mut retained, &mut pending_utf8, &buf[..n]);
            retaining = trim_output_tail(&mut retained, max_bytes);
            if !retaining {
                pending_utf8.clear();
            }
        }
    }

    if retaining && !pending_utf8.is_empty() {
        retained.push_str(&String::from_utf8_lossy(&pending_utf8));
    }
    let body = limit_text_tail_with_max_bytes(&retained, max_bytes);
    if !retaining {
        if body.is_empty() {
            return format!("{OVERSIZED_GRAPHEME_NOTICE}: read {total_bytes} bytes");
        }
        return format!(
            "{OVERSIZED_GRAPHEME_NOTICE}: retained {} of {total_bytes} bytes\n\n{body}",
            body.len()
        );
    }
    if total_bytes <= max_bytes {
        return body;
    }

    let retained_bytes = body.len();
    format!("{TRUNCATION_NOTICE}: last {retained_bytes} of {total_bytes} bytes\n\n{body}")
}

/// Decode complete UTF-8 scalars while retaining a partial scalar for the next
/// pipe read. Invalid sequences use the same replacement semantics as
/// `String::from_utf8_lossy` without corrupting valid scalars split across reads.
fn append_utf8_lossy(output: &mut String, pending: &mut Vec<u8>, bytes: &[u8]) {
    pending.extend_from_slice(bytes);
    let mut consumed = 0;
    while consumed < pending.len() {
        match std::str::from_utf8(&pending[consumed..]) {
            Ok(valid) => {
                output.push_str(valid);
                consumed = pending.len();
            }
            Err(error) => {
                let valid_end = consumed + error.valid_up_to();
                output.push_str(std::str::from_utf8(&pending[consumed..valid_end]).unwrap());
                consumed = valid_end;
                let Some(invalid_len) = error.error_len() else {
                    break;
                };
                output.push('\u{fffd}');
                consumed += invalid_len;
            }
        }
    }
    pending.drain(..consumed);
}

/// Keep a bounded complete-grapheme suffix.
///
/// Returns `false` when the active trailing grapheme alone exceeds the budget.
/// The caller must stop retaining later input because it cannot discard part of
/// that grapheme while still guaranteeing atomic output.
fn trim_output_tail(output: &mut String, max_bytes: usize) -> bool {
    if output.len() <= max_bytes {
        return true;
    }

    let Some((last_start, last)) = smelt_text::cell_width::grapheme_indices(output).next_back()
    else {
        return true;
    };
    let retaining = last.len() <= max_bytes;
    if !retaining {
        smelt_text::replace_range(output, last_start..output.len(), "");
    }

    let keep = smelt_text::grapheme_suffix(output, max_bytes).len();
    let remove = output.len() - keep;
    if remove > 0 {
        smelt_text::replace_range(output, 0..remove, "");
    }
    retaining
}

/// Result of [`run_async`]: `Done` for natural completion or timeout,
/// `Cancelled` when the cancellation token fired and the child was
/// killed before producing a status.
pub enum RunOutcome {
    Done(Output),
    Cancelled,
}

/// Configure a command so its child has no controlling terminal on Unix.
///
/// The child starts as a new session leader. Interactive programs that try to
/// open `/dev/tty` fail instead of taking over smelt's terminal while the tool
/// waits on captured pipes. This is a no-op on non-Unix platforms.
pub fn without_controlling_terminal(command: &mut std::process::Command) {
    configure_without_controlling_terminal(command);
}

#[cfg(unix)]
fn configure_without_controlling_terminal(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: `pre_exec` runs in the forked child before exec. The closure only
    // calls async-signal-safe `setsid` and builds an `io::Error` on failure, then
    // returns to the standard spawn path.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn configure_without_controlling_terminal(_command: &mut std::process::Command) {}

const LINE_TRUNCATION_NOTICE: &str = "[line truncated; remainder discarded]";

/// Buffered lines decoded with UTF-8 replacement semantics.
///
/// Valid scalars survive arbitrary pipe-read boundaries. Invalid byte sequences
/// become U+FFFD without ending the stream, and a final unterminated line is
/// returned normally. Lines larger than the configured byte limit retain a
/// complete-grapheme prefix and discard input until the next newline.
pub struct LossyLines<R> {
    reader: R,
    buffer: Vec<u8>,
    discarding_line: bool,
    max_line_bytes: usize,
}

impl<R> LossyLines<R>
where
    R: AsyncBufRead + Unpin,
{
    pub fn new(reader: R) -> Self {
        Self::with_max_line_bytes(reader, DEFAULT_MAX_BYTES)
    }

    fn with_max_line_bytes(reader: R, max_line_bytes: usize) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
            discarding_line: false,
            max_line_bytes,
        }
    }

    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                self.discarding_line = false;
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(self.take_line()));
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let content_len = newline.unwrap_or(available.len());
            let consumed = newline.map_or(content_len, |offset| offset + 1);

            if self.discarding_line {
                self.reader.consume(consumed);
                if newline.is_some() {
                    self.discarding_line = false;
                }
                continue;
            }

            let remaining = self.max_line_bytes.saturating_sub(self.buffer.len());
            let copied = content_len.min(remaining);
            self.buffer.extend_from_slice(&available[..copied]);
            let truncated = copied < content_len;
            self.reader.consume(consumed);
            debug_assert!(self.buffer.len() <= self.max_line_bytes);

            if truncated {
                let line = self.take_truncated_line();
                self.discarding_line = newline.is_none();
                return Ok(Some(line));
            }
            if newline.is_some() {
                return Ok(Some(self.take_line()));
            }
        }
    }

    fn take_truncated_line(&mut self) -> String {
        let complete_bytes = complete_utf8_prefix_len(&self.buffer);
        let decoded = String::from_utf8_lossy(&self.buffer[..complete_bytes]);
        let prefix_end = smelt_text::cell_width::grapheme_indices(&decoded)
            .next_back()
            .map(|(start, _)| start)
            .unwrap_or(0);
        let mut line = smelt_text::slice(&decoded, 0..prefix_end).to_string();
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(LINE_TRUNCATION_NOTICE);
        self.buffer.clear();
        line
    }

    fn take_line(&mut self) -> String {
        if self.buffer.last() == Some(&b'\r') {
            self.buffer.pop();
        }
        let line = String::from_utf8_lossy(&self.buffer).into_owned();
        self.buffer.clear();
        line
    }
}

fn complete_utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut consumed = 0;
    while consumed < bytes.len() {
        match std::str::from_utf8(&bytes[consumed..]) {
            Ok(_) => return bytes.len(),
            Err(error) => {
                consumed += error.valid_up_to();
                let Some(invalid_len) = error.error_len() else {
                    return consumed;
                };
                consumed += invalid_len;
            }
        }
    }
    consumed
}

/// Kill the process group whose id is the child's pid. No-op on non-Unix platforms.
pub fn kill_child_process_group(child: &tokio::process::Child) {
    kill_process_group(child.id());
}

#[cfg_attr(not(unix), allow(unused_variables))]
pub(crate) fn kill_process_group(leader: Option<u32>) {
    #[cfg(unix)]
    signal_process_group(leader, libc::SIGKILL);
}

/// Send `signal` to the process group that `leader` leads.
///
/// Children spawned through [`without_controlling_terminal`] are session leaders,
/// so their pid is also their process group id.
#[cfg(unix)]
pub(crate) fn signal_process_group(leader: Option<u32>, signal: i32) {
    if let Some(process_group) = leader.and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: the leader started its own session, so this negative pid
        // targets only its process group.
        unsafe {
            libc::kill(-process_group, signal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::LocalWorkspace;
    use tokio::io::BufReader;

    fn test_cwd() -> PathBuf {
        std::env::current_dir().expect("test process has a current directory")
    }

    fn test_options() -> Options {
        Options {
            cwd: test_cwd(),
            env: HashMap::new(),
            timeout: None,
            stdin: None,
            max_output_bytes: None,
            sandbox: None,
        }
    }

    async fn run(cmd: &str, args: &[&str], opts: &Options) -> Output {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match run_async(
            &LocalWorkspace::new(),
            cmd,
            &args,
            opts,
            CancellationToken::new(),
        )
        .await
        .unwrap()
        {
            RunOutcome::Done(out) => out,
            RunOutcome::Cancelled => panic!("unexpected cancellation"),
        }
    }

    #[tokio::test]
    async fn lossy_lines_retains_partial_bytes_when_read_is_cancelled() {
        use tokio::io::AsyncWriteExt;

        let (reader, mut writer) = tokio::io::duplex(64);
        let mut lines = LossyLines::new(BufReader::new(reader));
        writer.write_all(b"partial").await.unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(20), lines.next_line())
                .await
                .is_err()
        );

        writer.write_all(b" rest\n").await.unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("partial rest")
        );
    }

    #[tokio::test]
    async fn lossy_lines_bounds_unterminated_grapheme_and_resumes_after_newline() {
        use tokio::io::AsyncWriteExt;

        let (reader, mut writer) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            let mut output = String::from("a");
            output.extend(core::iter::repeat_n('\u{301}', 10_000));
            output.push_str("\nok\n");
            writer.write_all(output.as_bytes()).await.unwrap();
        });
        let mut lines = LossyLines::with_max_line_bytes(BufReader::new(reader), 32);

        let truncated = lines.next_line().await.unwrap().unwrap();
        assert_eq!(truncated, LINE_TRUNCATION_NOTICE);
        assert!(lines.buffer.len() <= lines.max_line_bytes);
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ok"));
        assert_eq!(lines.next_line().await.unwrap(), None);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn output_tail_keeps_grapheme_at_exact_budget_boundary() {
        let text = "abce\u{301}XYZ";
        let mut input = text.as_bytes();

        let output = read_output_tail(&mut input, "e\u{301}XYZ".len()).await;

        assert!(output.ends_with("e\u{301}XYZ"));
    }

    #[tokio::test]
    async fn output_tail_drops_grapheme_that_crosses_budget_boundary() {
        let text = "abce\u{301}XYZ";
        let mut input = text.as_bytes();

        let output = read_output_tail(&mut input, 5).await;

        assert!(output.ends_with("XYZ"));
        assert!(!output.ends_with("\u{301}XYZ"));
    }

    #[tokio::test]
    async fn output_tail_stops_retaining_an_oversized_grapheme() {
        let text = format!("a{}later", "\u{301}".repeat(10_000));
        let mut input = text.as_bytes();

        let output = read_output_tail(&mut input, 32).await;

        assert!(output.contains(OVERSIZED_GRAPHEME_NOTICE));
        assert!(!output.contains("later"));
        assert!(!output.contains('\u{301}'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn renderer_contract_round_trips_through_a_real_process() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("renderer");
        std::fs::write(
            &path,
            "#!/bin/sh\npayload=$(cat)\nprintf '%s' \"$payload\" >&2\nprintf '%s' '{\"status\":200,\"final_url\":\"https://example.com/final\",\"html\":\"'\nhead -c 200000 /dev/zero | tr '\\000' x\nprintf '%s' '\",\"truncated\":false}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request =
            r#"{"url":"https://example.com","timeout_ms":30000,"max_response_bytes":5242880}"#;

        let outcome = run_async(
            &LocalWorkspace::new(),
            path.to_str().unwrap(),
            &[],
            &Options {
                stdin: Some(request.into()),
                max_output_bytes: Some(300_000),
                ..test_options()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let RunOutcome::Done(output) = outcome else {
            panic!("renderer was unexpectedly cancelled");
        };
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stderr, request);
        let response: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(response["final_url"], "https://example.com/final");
        assert_eq!(response["html"].as_str().unwrap().len(), 200_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_process_with_oversized_grapheme_stays_bounded() {
        let mut options = test_options();
        options.max_output_bytes = Some(32);

        let out = run(
            "sh",
            &[
                "-c",
                "printf a; i=0; while [ $i -lt 10000 ]; do printf '\\314\\201'; i=$((i + 1)); done; printf later",
            ],
            &options,
        )
        .await;

        assert_eq!(out.exit_code, 0);
        assert!(out.stdout.contains(OVERSIZED_GRAPHEME_NOTICE));
        assert!(!out.stdout.contains("later"));
        assert!(!out.stdout.contains('\u{301}'));
    }

    #[tokio::test]
    async fn run_echo_captures_stdout() {
        let out = run("sh", &["-c", "echo hello"], &test_options()).await;
        assert!(out.stdout.contains("hello"));
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn run_preserves_unicode_split_across_pipe_reads() {
        let expected = "besta\u{308}tigt 日本 👩\u{200d}💻";
        let out = run(
            "sh",
            &[
                "-c",
                "printf 'besta'; printf '\\314'; sleep 0.01; printf '\\210tigt 日本 👩‍💻'",
            ],
            &test_options(),
        )
        .await;

        assert_eq!(out.stdout, expected);
    }

    #[tokio::test]
    async fn run_propagates_exit_code() {
        let out = run("sh", &["-c", "exit 42"], &test_options()).await;
        assert_eq!(out.exit_code, 42);
    }

    #[tokio::test]
    async fn run_pipes_stdin_to_child() {
        let opts = Options {
            stdin: Some("hello world".into()),
            ..test_options()
        };
        let out = run("cat", &[], &opts).await;
        assert_eq!(out.stdout, "hello world");
    }

    #[tokio::test]
    async fn run_honors_cwd() {
        let tmp = tempfile::TempDir::new().unwrap();
        let opts = Options {
            cwd: tmp.path().to_path_buf(),
            ..test_options()
        };
        let out = run("pwd", &[], &opts).await;
        assert!(out.stdout.contains(tmp.path().to_string_lossy().as_ref()));
    }

    #[tokio::test]
    async fn run_times_out_long_command() {
        let opts = Options {
            timeout: Some(Duration::from_millis(100)),
            ..test_options()
        };
        let out = run("sh", &["-c", "sleep 5"], &opts).await;
        assert!(out.timed_out);
        assert_eq!(out.exit_code, -1);
    }

    #[tokio::test]
    async fn run_passes_custom_env_to_child() {
        let mut env = HashMap::new();
        env.insert("SMELT_TEST_VAR".into(), "from_test".into());
        let opts = Options {
            env,
            ..test_options()
        };
        let out = run("sh", &["-c", "echo $SMELT_TEST_VAR"], &opts).await;
        assert!(out.stdout.contains("from_test"));
    }

    #[tokio::test]
    async fn run_sets_noninteractive_environment_defaults() {
        let out = run(
            "sh",
            &[
                "-c",
                "printf '%s' \"$GIT_EDITOR|$GIT_SEQUENCE_EDITOR|$GIT_PAGER|$PAGER|$EDITOR|$VISUAL\"",
            ],
            &test_options(),
        )
        .await;
        assert_eq!(out.stdout, "true|true|cat|cat|true|true");
    }

    #[tokio::test]
    async fn run_custom_env_overrides_noninteractive_defaults() {
        let mut env = HashMap::new();
        env.insert("GIT_EDITOR".into(), "custom-editor".into());
        let opts = Options {
            env,
            ..test_options()
        };
        let out = run("sh", &["-c", "printf '%s' \"$GIT_EDITOR\""], &opts).await;
        assert_eq!(out.stdout, "custom-editor");
    }

    #[tokio::test]
    async fn run_captures_stderr_separately() {
        let out = run("sh", &["-c", "echo err 1>&2"], &test_options()).await;
        assert_eq!(out.exit_code, 0);
        assert!(out.stderr.contains("err"));
        assert!(!out.stdout.contains("err"));
    }

    #[tokio::test]
    async fn run_returns_io_error_for_nonexistent_binary() {
        let args: Vec<String> = Vec::new();
        let result = run_async(
            &LocalWorkspace::new(),
            "__definitely_no_such_command__",
            &args,
            &test_options(),
            CancellationToken::new(),
        )
        .await;
        assert!(result.is_err());
    }
}
