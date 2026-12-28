//! systemd user scopes. A shell job runs in one, which holds everything that
//! the job starts, even a process that leaves its session and process group.

use std::io;
use std::process::{ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::process::Command;

/// Runs a program in a new scope and becomes it, so the process ID stays.
pub const LAUNCHER: &str = "systemd-run";
const LAUNCH_ARGS: [&str; 4] = ["--user", "--scope", "--quiet", "--expand-environment=no"];
/// Running out of memory ends the whole job.
const JOB_OOM_POLICY: &str = "--property=OOMPolicy=kill";
const JOB_PREFIX: &str = "smelt-job-";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

/// The scope of one shell job.
#[derive(Clone, Debug)]
pub struct JobScope {
    unit: String,
}

pub struct Status {
    /// Whether the scope still holds a process.
    pub active: bool,
    pub out_of_memory: bool,
}

/// Whether this machine can run jobs in scopes.
pub async fn available() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let mut command = Command::new(LAUNCHER);
    command
        .args(LAUNCH_ARGS)
        .args([JOB_OOM_POLICY, "--", "true"]);
    run(command).await.is_ok_and(|status| status.success())
}

/// The start of a command that runs a program outside the job that this process
/// is part of. `None` outside a job, or where systemd is out of reach.
pub(crate) async fn leave_job() -> Option<std::process::Command> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    if !in_job(&cgroup) || !available().await {
        return None;
    }
    let mut command = std::process::Command::new(LAUNCHER);
    command
        .args(LAUNCH_ARGS)
        .args(["--collect", "--property=OOMPolicy=continue", "--"]);
    Some(command)
}

fn in_job(cgroup: &str) -> bool {
    cgroup
        .split(['/', '\n'])
        .any(|name| name.starts_with(JOB_PREFIX) && name.ends_with(".scope"))
}

impl JobScope {
    #[allow(clippy::new_without_default)] // Every scope is another one.
    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            unit: format!("{JOB_PREFIX}{}-{id}.scope", std::process::id()),
        }
    }

    /// Arguments for [`LAUNCHER`]. More options, `--` and the program follow.
    pub fn launch_args(&self) -> impl Iterator<Item = &str> {
        LAUNCH_ARGS
            .into_iter()
            .chain([JOB_OOM_POLICY, "--unit", &self.unit])
    }

    /// Kills everything in the scope.
    pub async fn stop(&self) {
        let _ = run(self.systemctl(&["kill", "--kill-whom=all", "--signal=SIGKILL"])).await;
        // A scope registration can outlive a wrapper killed during startup.
        // Killing members alone does not retire that empty scope.
        let _ = run(self.systemctl(&["stop", "--no-block"])).await;
    }

    /// Forgets that the scope failed.
    pub async fn reset_failed(&self) {
        let _ = run(self.systemctl(&["reset-failed"])).await;
    }

    pub async fn status(&self) -> io::Result<Status> {
        let command = self.systemctl(&[
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            "--property=Result",
        ]);
        let output = output(command, COMMAND_TIMEOUT).await?;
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
        let active_state = property("ActiveState")
            .ok_or_else(|| io::Error::other("systemctl omitted ActiveState"))?;
        Ok(Status {
            active: load_state != "not-found"
                && matches!(active_state, "active" | "activating" | "deactivating"),
            out_of_memory: property("Result") == Some("oom-kill"),
        })
    }

    fn systemctl(&self, args: &[&str]) -> Command {
        let mut command = Command::new("systemctl");
        command.arg("--user").args(args).arg(&self.unit);
        command
    }
}

async fn run(mut command: Command) -> io::Result<ExitStatus> {
    command.stdout(Stdio::null());
    Ok(output(command, COMMAND_TIMEOUT).await?.status)
}

/// What the command printed to a stdout that is not set yet.
async fn output(mut command: Command, timeout: Duration) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "systemd command timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_processes_in_a_job_scope_are_in_a_job() {
        let app = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        assert!(in_job(&format!("{app}/smelt-job-7-1.scope\n")));
        assert!(!in_job(&format!("{app}/run-p7-i8.scope\n")));
        assert!(!in_job("0::/user.slice/user-1000.slice/session-3.scope\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_kills_and_reaps_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("command.pid");
        let mut timeout = Duration::from_millis(100);
        // A busy machine can take longer than the timeout to start the shell.
        let (error, pid) = loop {
            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg(format!("echo $$ > '{}'; sleep 30", pid_file.display()));
            let error = output(command, timeout).await.unwrap_err();
            let pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok());
            if let Some(pid) = pid {
                break (error, pid);
            }
            timeout *= 2;
        };

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        tokio::time::timeout(smelt_test_support::wait::WATCHDOG, async {
            // SAFETY: signal 0 only checks that the process exists.
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the timed command outlived its timeout");
    }
}
