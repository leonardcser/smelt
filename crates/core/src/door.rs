//! The door of a session: the one socket that its own commands reach, also
//! from the sandbox. Any of them may mark the work as completed. A command
//! with a pass may start sessions and use those, but no others.
use crate::session_control::Completion;
use crate::starter::Starter;
use protocol::event::{CONTROL_SOCKET_ENV, DOOR_KEY_ENV};
use serde::Deserialize;
use smelt_control::door::Request;
use smelt_control::wire::{self, Envelope, Operation, Reply};
use smelt_control::{Client, ControlError, Receipt, SessionError, Start, Started, Submission};
use smelt_paths::runtime_dir::{create_private_dir, runtime_root};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

type Passes = Mutex<HashMap<String, Arc<Grant>>>;

pub(crate) struct Door {
    path: PathBuf,
    lock_path: PathBuf,
    /// Held for the process lifetime; a later process removes the socket once it
    /// can take this lock, so a killed process leaves nothing behind for long.
    _lock: File,
    passes: Arc<Passes>,
    runtime: tokio::runtime::Handle,
    task: tokio::task::JoinHandle<()>,
}

impl Door {
    pub fn open(completion: Arc<Mutex<Completion>>) -> io::Result<Self> {
        Self::open_in(&runtime_root().join("smelt").join("control"), completion)
    }

    fn open_in(directory: &Path, completion: Arc<Mutex<Completion>>) -> io::Result<Self> {
        let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        create_private_dir(directory)?;
        remove_abandoned(directory);
        let name = format!(
            "{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let lock_path = directory.join(format!("{name}.lock"));
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        lock.try_lock().map_err(io::Error::other)?;
        let path = directory.join(format!("{name}.sock"));
        let listener = tokio::net::UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        let passes = Arc::new(Passes::default());
        let known = Arc::clone(&passes);
        let task = runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (completion, known) = (Arc::clone(&completion), Arc::clone(&known));
                let answer = |request| answer(request, completion, known);
                tokio::spawn(smelt_control::door::serve(stream, answer));
            }
        });
        Ok(Self {
            path,
            lock_path,
            _lock: lock,
            passes,
            runtime,
            task,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lets the command that gets the pass start sessions like `starter`.
    pub fn admit(&self, starter: Starter, allowance: Allowance) -> Pass {
        let key = smelt_llm::random_uuid();
        let grant = Arc::new(Grant {
            starter,
            turns: Arc::new(Semaphore::new(allowance.at_once)),
            allowance,
            begun: AtomicUsize::new(0),
            started: Mutex::default(),
            ended: CancellationToken::new(),
        });
        self.passes
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::clone(&grant));
        Pass {
            key,
            socket: self.path.clone(),
            grant,
            passes: Arc::clone(&self.passes),
            runtime: self.runtime.clone(),
        }
    }
}

impl Drop for Door {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// Removes the doors of processes that exited without cleaning up.
fn remove_abandoned(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let lock_path = entry.path();
        if lock_path.extension().and_then(|ext| ext.to_str()) != Some("lock") {
            continue;
        }
        let Ok(lock) = OpenOptions::new().write(true).open(&lock_path) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            let _ = std::fs::remove_file(lock_path.with_extension("sock"));
            let _ = std::fs::remove_file(&lock_path);
        }
    }
}

async fn answer(
    request: Request,
    completion: Arc<Mutex<Completion>>,
    passes: Arc<Passes>,
) -> Reply {
    let admitted = |key: &String| {
        let grant = passes.lock().unwrap().get(key).cloned();
        grant.ok_or_else(|| SessionError::from("the command that got this key ended"))
    };
    match request {
        Request::Complete { session, turn } => {
            completion.lock().unwrap().request(&session, turn)?;
            Ok(serde_json::Value::Null)
        }
        Request::Start { key, start } => {
            let grant = admitted(&key)?;
            let started = grant.until_ended(grant.start(start)).await?;
            Ok(serde_json::json!(wire::Started::from(started)))
        }
        Request::Call { key, call } => {
            let grant = admitted(&key)?;
            grant.until_ended(grant.call(call)).await
        }
    }
}

/// How much a command may do with its pass. Whoever hands it out decides.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allowance {
    /// How many sessions it may start.
    limit: usize,
    /// How many of them may work at once. More wait for their turn.
    at_once: usize,
    /// The other machines it may start them on.
    #[serde(default)]
    hosts: Vec<String>,
    /// What its sessions start with, unless it chooses something else.
    #[serde(default)]
    start: Start,
}

/// Lets one command start sessions and use those. Dropping it cancels what
/// the command asked for and ends its sessions.
pub struct Pass {
    key: String,
    socket: PathBuf,
    grant: Arc<Grant>,
    passes: Arc<Passes>,
    runtime: tokio::runtime::Handle,
}

impl Pass {
    /// What the command needs in its environment.
    pub fn env(&self) -> [(String, String); 2] {
        let socket = self.socket.to_string_lossy().into_owned();
        [
            (CONTROL_SOCKET_ENV.into(), socket),
            (DOOR_KEY_ENV.into(), self.key.clone()),
        ]
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        self.passes.lock().unwrap().remove(&self.key);
        self.grant.ended.cancel();
        for session in std::mem::take(&mut *self.grant.started.lock().unwrap()) {
            let client = self.grant.starter.client(&session);
            let starter = self.grant.starter.session.clone();
            self.runtime
                .spawn(async move { end(&client, &starter).await });
        }
    }
}

/// Cancels what `starter` gave the session, and ends its process unless the
/// user looks at it or gave it work too.
async fn end(client: &Client, starter: &str) -> Result<(), SessionError> {
    for submission in client.submissions().await? {
        let ours = submission.from.as_deref() == Some(starter);
        if ours && matches!(&*submission.state, "queued" | "preparing" | "running") {
            let _ = client.withdraw(submission.submission.as_str()).await;
        }
    }
    for _ in 0..50 {
        if client.status().await?.report.window.is_some() || client.stop().await.is_ok() {
            break;
        }
        // A native agent works until it has taken the interrupt.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// What one command may do, and the sessions it started.
struct Grant {
    starter: Starter,
    allowance: Allowance,
    turns: Arc<Semaphore>,
    /// How many starts it asked for, also those that failed.
    begun: AtomicUsize,
    /// By address.
    started: Mutex<Vec<String>>,
    ended: CancellationToken,
}

impl Grant {
    async fn until_ended<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, SessionError>>,
    ) -> Result<T, SessionError> {
        self.ended
            .run_until_cancelled(work)
            .await
            .unwrap_or_else(|| Err("the command that asked ended".into()))
    }

    async fn start(&self, mut asked: Start) -> Result<Started, SessionError> {
        // Its code would run outside the sandbox, and its key would approve
        // what the user did not.
        if asked.lua.is_some() || asked.approver.is_some() {
            return Err("a sandboxed command may not choose lua or approver".into());
        }
        if let Some(session) = &asked.resume {
            asked.resume = Some(self.own(session)?);
        }
        let host = asked.take_host()?;
        if let Some(name) = &host {
            if !self.allowance.hosts.contains(name) {
                return Err(format!("this command may not start sessions on '{name}'").into());
            }
        }
        let given = &self.allowance.start;
        // Another machine has models of its own.
        let model = given.model.clone().filter(|_| host.is_none());
        let start = Start {
            host,
            model: asked.model.or(model),
            mode: asked.mode.or_else(|| given.mode.clone()),
            reasoning: asked.reasoning.or_else(|| given.reasoning.clone()),
            unattended: asked.unattended || given.unattended,
            approver: given.approver.clone(),
            lua: given.lua.clone(),
            idle_exit: asked.idle_exit.or(given.idle_exit),
            started_by: Some(self.starter.session.clone()),
            ..asked
        };
        if let Some(session) = start.keyed_session() {
            self.allow_running(start.host.as_deref(), &session).await?;
        }
        let turn = match start.task {
            Some(_) => Some(self.turn().await?),
            None => None,
        };
        let limit = self.allowance.limit;
        if start.resume.is_none() && self.begun.fetch_add(1, Ordering::Relaxed) >= limit {
            return Err(format!("this command already started {limit} sessions").into());
        }
        let started = self.starter.start(start).await?;
        let address = started.session.address();
        let mut sessions = self.started.lock().unwrap();
        if !sessions.contains(&address) {
            sessions.push(address);
        }
        drop(sessions);
        if let (Some(turn), Some(task)) = (turn, &started.task) {
            hold(turn, task.clone());
        }
        Ok(started)
    }

    /// A session with a known key may still run with what an earlier command
    /// was allowed.
    async fn allow_running(&self, host: Option<&str>, id: &str) -> Result<(), SessionError> {
        let address = host.map_or_else(|| id.to_owned(), |host| format!("{host}/{id}"));
        let status = match self.starter.client(&address).status().await {
            Err(SessionError::Control(
                ControlError::UnknownSession
                | ControlError::NotRunning { .. }
                | ControlError::Disconnected,
            )) => return Ok(()),
            status => status?.report,
        };
        let mode = status.session.mode.unwrap_or_default();
        match host {
            Some(_) => self.starter.allow_mode(&mode).map(drop)?,
            None => (self.starter).allow(&mode, &[status.workspace.cwd.into()])?,
        }
        Ok(())
    }

    async fn call(&self, call: Envelope) -> Reply {
        let session = self.own(&call.session)?;
        if !open_to_commands(&call.operation) {
            return Err("a sandboxed command may not do that to a session".into());
        }
        let client = self.starter.client(&session);
        if !call.operation.gives_work() {
            return client.call(call.operation).await;
        }
        let turn = self.turn().await?;
        let reply = client.call(call.operation).await?;
        let sent: Submission =
            serde_json::from_value(reply.clone()).map_err(|error| error.to_string())?;
        hold(turn, client.receipt(sent.submission));
        Ok(reply)
    }

    /// The address of the session it started that `selector` names, whose ID may
    /// be cut to 8 or more characters.
    fn own(&self, selector: &str) -> Result<String, SessionError> {
        let started = self.started.lock().unwrap();
        let id = selector.rsplit('/').next().unwrap_or_default();
        let mut matches = started
            .iter()
            .filter(|address| id.len() >= 8 && address.starts_with(selector));
        match (matches.next(), matches.next()) {
            (Some(session), None) => Ok(session.clone()),
            _ => Err("this command started no such session".into()),
        }
    }

    async fn turn(&self) -> Result<OwnedSemaphorePermit, SessionError> {
        let turn = Arc::clone(&self.turns).acquire_owned().await;
        turn.map_err(|error| error.to_string().into())
    }
}

/// Keeps `turn` until the submission ends.
fn hold(turn: OwnedSemaphorePermit, task: Receipt) {
    tokio::spawn(async move {
        let _ = task.wait().await;
        drop(turn);
    });
}

/// What a command needs to give work and read results. The rest could widen
/// what the session may do.
fn open_to_commands(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Get
            | Operation::Submissions
            | Operation::Submission { .. }
            | Operation::Turn { .. }
            | Operation::Turns { .. }
            | Operation::Messages { .. }
            | Operation::Last
            | Operation::Usage { refresh: None }
            | Operation::Send { .. }
            | Operation::Wait { .. }
            | Operation::Withdraw { .. }
            | Operation::Ask { .. }
            | Operation::Steer { .. }
            | Operation::Cancel { .. }
            // What the user has open is not for an agent to drop.
            | Operation::Stop { now: false }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn opening_removes_the_doors_of_exited_processes_only() {
        let directory = tempfile::tempdir().unwrap();
        let exited = directory.path().join("1-a.lock");
        std::fs::write(&exited, "").unwrap();
        std::fs::write(exited.with_extension("sock"), "").unwrap();
        let live = directory.path().join("2-b.lock");
        let live_lock = File::create(&live).unwrap();
        live_lock.try_lock().unwrap();
        std::fs::write(live.with_extension("sock"), "").unwrap();

        let door = Door::open_in(directory.path(), Arc::default()).unwrap();

        assert!(!exited.exists() && !exited.with_extension("sock").exists());
        assert!(live.exists() && live.with_extension("sock").exists());
        assert!(door.path.exists() && door.lock_path.exists());
        let (path, lock_path) = (door.path.clone(), door.lock_path.clone());
        drop(door);
        assert!(!path.exists() && !lock_path.exists());
    }
}
