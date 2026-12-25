//! Starts a session in a process of its own. It belongs to nobody: it outlives
//! whoever started it, and any client that knows its ID can use it.
use crate::local::{ended, runs};
use crate::public_status::{read_status_for_pid, StatusReport};
use crate::{wire, Client, Host, Receipt, SessionError};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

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
        ended(&known).await?;
        let runs = || runs(&known, |report| Ok(report.messages));
        if runs()? {
            return give_task(known.clone(), start).await;
        }
        match self.launch(&start).await {
            Ok((session, starting)) => starting.with_task(session, start).await,
            // Someone else started it first.
            Err(_) if runs()? => give_task(known.clone(), start).await,
            Err(error) => Err(error),
        }
    }

    async fn launch(&self, start: &Start) -> Result<(String, Starting), SessionError> {
        let cwd = start.cwd.as_deref().map(smelt_paths::expand_tilde);
        if let Some(cwd) = cwd.as_ref().filter(|cwd| !cwd.is_dir()) {
            return Err(format!("{} is not a directory", cwd.display()).into());
        }
        let controls = |report: &StatusReport| report.control.is_some();
        self.spawn(start.args(), cwd.as_deref(), controls).await
    }

    pub(crate) async fn show(
        &self,
        id: &str,
        flags: &[OsString],
        cwd: Option<&Path>,
    ) -> Result<(), SessionError> {
        ended(id).await?;
        let runs = || runs(id, StatusReport::can_be_shown);
        if runs()? {
            return Ok(());
        }
        let args = ["--attended".into(), format!("--session-id={id}").into()];
        let args = args.iter().chain(flags);
        let started = self
            .spawn(args, cwd, |report| report.attachable == Some(true))
            .await;
        match started {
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
            if let Ok(status) = read_status_for_pid(pid) {
                if ready(&status.report) {
                    return Ok(status.report.session.id);
                }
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
    #[cfg(not(unix))]
    let _ = command;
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
