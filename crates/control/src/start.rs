//! Starts a session in a process of its own. It belongs to nobody: it outlives
//! whoever started it, and any client that knows its ID can use it.
use crate::local::{ended, runs, HANDOVER};
use crate::public_status::{read_status_for_pid, StatusReport};
use crate::{wire, Client, ControlError, Host, Receipt, SessionError};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, Instant};

/// Loading a large session or a slow config takes seconds, not minutes.
const READY: Duration = Duration::from_secs(60);

/// How to start sessions like this process would.
#[derive(Clone, Debug)]
pub struct Launcher {
    /// The installed executable. Resolved for every start, so a session
    /// started after an upgrade runs the new version.
    pub exe: PathBuf,
    /// Holds what each session prints, such as failed turns.
    pub logs: PathBuf,
    /// Launch flags that select the user's config.
    pub config: Vec<String>,
}

/// The session to start. What is absent comes from the config, or from the
/// saved session that continues.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Start {
    /// Its first prompt, or the next one of a session that continues.
    pub task: Option<String>,
    /// Retry key: starting again with the same key and starter continues the
    /// same session, and gives it the same task only once.
    pub key: Option<String>,
    /// The machine to start it on, as the one that is asked names it. Everything
    /// else is about that machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The session that starts it. A label, not a credential.
    pub started_by: Option<String>,
    /// Continue this session, in the directory it worked in. One that already
    /// runs stays as it is.
    pub resume: Option<String>,
    /// Defaults to the starter's directory, or on another machine to the one
    /// that a login starts in. A relative one starts from there.
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub reasoning: Option<String>,
    /// Nobody answers: calls that need approval are denied, and the model
    /// cannot ask. Otherwise the session waits until someone does.
    pub unattended: bool,
    /// The public key that signs approvals.
    pub approver: Option<String>,
    /// Runs in the session after its config, to specialize it. Sessions that it
    /// starts run it too.
    pub lua: Option<String>,
    /// Exit after this many seconds without work.
    pub idle_exit: Option<u64>,
}

/// What a start left behind.
#[derive(Clone, Debug)]
pub struct Started {
    pub session: Client,
    /// The task it got.
    pub task: Option<Receipt>,
}

impl Start {
    /// The session that the key names. Every starter has keys of its own.
    pub fn keyed_session(&self) -> Option<String> {
        let name = (&self.started_by, self.key.as_ref()?);
        let name = serde_json::json!(name).to_string();
        let digest = ring::digest::digest(&ring::digest::SHA256, name.as_bytes());
        Some(crate::approval::encode(digest.as_ref()))
    }

    /// Whether giving the task again after `error` cannot give it twice.
    fn may_repeat(&self, error: &ControlError) -> bool {
        match error {
            ControlError::UnknownSession | ControlError::NotRunning { .. } => true,
            ControlError::Disconnected => self.key.is_some(),
            _ => false,
        }
    }

    fn args(&self) -> impl Iterator<Item = String> {
        let flag = |name: &str, value: &Option<String>| {
            // Attached, so a value can never read as another flag.
            value.as_ref().map(|value| format!("--{name}={value}"))
        };
        [
            Some("--detached".into()),
            Some("--control".into()),
            flag("resume", &self.resume),
            flag("session-id", &self.keyed_session()),
            flag("started-by", &self.started_by),
            flag("model", &self.model),
            flag("mode", &self.mode),
            flag("reasoning-effort", &self.reasoning),
            self.unattended.then(|| "--set=unattended=true".into()),
            flag("idle-exit", &self.idle_exit.map(|s| s.to_string())),
            self.approver
                .as_ref()
                .map(|key| format!("--set=control_approver={key}")),
            flag("lua", &self.lua),
        ]
        .into_iter()
        .flatten()
    }
}

impl Launcher {
    pub(crate) async fn start(&self, start: Start) -> Result<wire::Started, SessionError> {
        let known = match (&start.resume, &start.key) {
            (Some(_), Some(_)) => return Err("a resumed session needs no key; drop it".into()),
            (Some(_), None) if start.cwd.is_some() => {
                return Err("a resumed session keeps its directory; drop cwd".into())
            }
            (Some(session), None) => Some(session.clone()),
            (None, _) => start.keyed_session(),
        };
        let Some(known) = known else {
            let (session, starting) = self.launch(&start).await?;
            return starting.with_task(session, start).await;
        };
        let runs = || runs(&known, |report| report.messages);
        let deadline = Instant::now() + HANDOVER;
        loop {
            ended(&known).await?;
            let given = if runs()? {
                give_task(known.clone(), start.clone()).await
            } else {
                match self.launch(&start).await {
                    Ok((session, starting)) => return starting.with_task(session, start).await,
                    // Someone else started it first.
                    Err(_) if runs()? => give_task(known.clone(), start.clone()).await,
                    Err(error) => return Err(error),
                }
            };
            match given {
                // Its process ended meanwhile.
                Err(SessionError::Control(error))
                    if start.may_repeat(&error) && Instant::now() < deadline => {}
                given => return given,
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn launch(&self, start: &Start) -> Result<(String, Starting), SessionError> {
        let cwd = start.cwd.as_deref().map(smelt_paths::expand_tilde);
        if let Some(cwd) = cwd.as_ref().filter(|cwd| !cwd.is_dir()) {
            return Err(format!("{} is not a directory", cwd.display()).into());
        }
        // A session that takes long to open has no control yet.
        let controls = |report: &StatusReport| report.ready && report.control.is_some();
        self.spawn(start.args(), cwd.as_deref(), controls).await
    }

    pub(crate) async fn show(
        &self,
        id: &str,
        flags: &[OsString],
        cwd: Option<&Path>,
    ) -> Result<(), SessionError> {
        ended(id).await?;
        let runs = || runs(id, |report| report.attachable);
        if runs()? {
            return Ok(());
        }
        let args = ["--attended".into(), format!("--session-id={id}").into()];
        let args = args.iter().chain(flags);
        // The UI follows a launch that fails too, and tells the user why.
        match self.spawn(args, cwd, |report| report.attachable).await {
            Ok((_, starting)) => {
                starting.leave_running();
                Ok(())
            }
            // Someone else started it first.
            Err(_) if runs()? => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn spawn(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        cwd: Option<&Path>,
        ready: impl Fn(&StatusReport) -> bool,
    ) -> Result<(String, Starting), SessionError> {
        let (log, output) =
            create_log(&self.logs).map_err(|e| format!("cannot create the session log: {e}"))?;
        let mut command = Command::new(&self.exe);
        command
            .args(&self.config)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(output);
        if let Some(cwd) = cwd {
            let cwd = std::path::absolute(cwd).map_err(|e| e.to_string())?;
            command.current_dir(&cwd).env("PWD", cwd);
        }
        for name in protocol::event::CONTROL_ENV_KEYS {
            command.env_remove(name);
        }
        detach(command.as_std_mut());
        let child = command
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", self.exe.display()))?;
        let mut starting = Starting(Some(child));
        let session = timeout(READY, starting.ready(ready))
            .await
            .unwrap_or_else(|_| Err("the session did not start in time".into()));
        match session {
            Ok(session) => Ok((session, starting)),
            Err(error) => {
                let printed = std::fs::read_to_string(&log).unwrap_or_default();
                let _ = std::fs::remove_file(&log);
                let reason = printed.trim();
                Err(match reason.strip_prefix("error: ").unwrap_or(reason) {
                    "" => error,
                    reason => reason.into(),
                })
            }
        }
    }
}

async fn give_task(session: String, start: Start) -> Result<wire::Started, SessionError> {
    let Some(task) = start.task else {
        return Ok(wire::Started {
            session,
            submission: None,
        });
    };
    let mut client = Host::here().session(&session);
    if let Some(starter) = start.started_by {
        client = client.from_session(starter);
    }
    let receipt = match start.key {
        Some(key) => client.submit_keyed(task, key).await?,
        None => client.submit(task).await?,
    };
    Ok(wire::Started {
        session,
        submission: Some(receipt.id().clone()),
    })
}

/// A process that does not have all it needs yet. Dropping it ends the process
/// with everything it started.
struct Starting(Option<Child>);

impl Starting {
    async fn with_task(self, session: String, start: Start) -> Result<wire::Started, SessionError> {
        let started = give_task(session, start).await?;
        self.leave_running();
        Ok(started)
    }

    fn leave_running(mut self) {
        // The runtime reaps the process when it exits.
        self.0 = None;
    }

    async fn ready(
        &mut self,
        ready: impl Fn(&StatusReport) -> bool,
    ) -> Result<String, SessionError> {
        let child = self.0.as_mut().expect("the process is starting");
        let pid = child.id().ok_or("the session exited")?;
        loop {
            match read_status_for_pid(pid) {
                Ok(status) if ready(&status.report) => return Ok(status.report.session.id),
                // The installed smelt is of another version.
                Err(error) if error.kind() == ErrorKind::InvalidData => {
                    return Err(error.to_string().into());
                }
                _ => {}
            }
            tokio::select! {
                status = child.wait() => {
                    let status = status.map_err(|e| e.to_string())?;
                    return Err(format!("the session exited: {status}").into());
                }
                _ = sleep(Duration::from_millis(5)) => {}
            }
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: the process is not reaped, so its ID still names the
            // group that it leads.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
        let _ = child.start_kill();
    }
}

/// Gives the process that `command` starts a session of its own, so closing
/// the starter's terminal or interrupting it there never reaches it.
pub fn detach(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the hook runs in the forked child and only calls `setsid`,
        // which is async-signal-safe.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        // The process gets a console that nobody sees, which the commands it
        // runs share instead of opening windows of their own.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

fn create_log(dir: &Path) -> std::io::Result<(PathBuf, File)> {
    static STARTED: AtomicU32 = AtomicU32::new(0);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!(
        "{}-{}-{}.stderr",
        protocol::clock::unix_secs(SystemTime::now()),
        std::process::id(),
        STARTED.fetch_add(1, Ordering::Relaxed),
    ));
    let mut options = File::options();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok((path.clone(), options.open(path)?))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::public_status::StatusPublisher;
    use crate::transport::address;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[tokio::test]
    async fn a_keyed_task_goes_out_again_when_its_session_hangs_up() {
        let environment = smelt_test_support::ProcessEnvironmentGuard::capture();
        let dir = tempfile::tempdir().unwrap();
        environment.set_var("XDG_RUNTIME_DIR", dir.path());
        let start = Start {
            task: Some("review".into()),
            key: Some("one".into()),
            ..Start::default()
        };
        let session = start.keyed_session().unwrap();
        let mut status = StatusPublisher::new().unwrap();
        let report = json!({
            "messages": true, "attachable": true, "ready": true, "state": "idle", "focused": false, "running_procs": 0,
            "running_agents": 0, "workspace": {"cwd": "/", "root": "/", "project": "p"},
            "session": {"id": session, "created_at_ms": 0},
        });
        status
            .publish(serde_json::from_value(report).unwrap())
            .unwrap();
        let listener = UnixListener::bind(address(std::process::id()).unwrap()).unwrap();
        let owner = std::thread::spawn(move || {
            let read = || {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                (stream, line)
            };
            let (hangs_up, first) = read();
            drop(hangs_up);
            let (mut stream, second) = read();
            assert_eq!(first, second);
            let submission = protocol::session::SubmissionId::new(1);
            let accepted =
                json!({"Ok": {"submission": submission, "key": "one", "accepted": true}});
            writeln!(stream, "{accepted}").unwrap();
        });

        let launcher = Launcher {
            exe: "false".into(),
            logs: dir.path().join("logs"),
            config: Vec::new(),
        };
        let started = launcher.start(start).await.unwrap();
        assert_eq!(started.session, session);
        assert!(started.submission.is_some());
        owner.join().unwrap();
    }
}
