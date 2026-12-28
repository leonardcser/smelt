//! Where sessions live: this machine, another one, or what a sandboxed command
//! may reach.
//!
//! Every host has the same methods, and names other machines like `ssh` on it
//! does, or `@name` if they connected to it. A session has an address as a host sees it: its ID, behind the name of
//! its machine if that is another one, such as `dev-vm/<id>`.
use crate::local::{self, Here};
use crate::public_status::Inventory;
use crate::remote::Remote;
use crate::{
    wire, Client, ControlError, Door, Match, Program, SavedSession, SessionError, Start, Started,
    UsageGroup, UsageQuery, Watch,
};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;

/// Cheap to clone. Clones share the connections to other machines.
#[derive(Clone)]
pub struct Host(pub(crate) Place, pub(crate) Observers);

#[derive(Clone, Default)]
pub(crate) struct Observers {
    pub sent: Option<Observer>,
    started: Option<Observer>,
}

type Observer = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Clone)]
pub(crate) enum Place {
    Here(Arc<Local>),
    /// The session that runs this command.
    Door(Door),
    Remote(Remote),
}

pub(crate) struct Local {
    pub here: Here,
    /// The machines that were asked for so far.
    remotes: Mutex<HashMap<String, Remote>>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Host").field(&self.name()).finish()
    }
}

impl From<Here> for Host {
    fn from(here: Here) -> Self {
        Self(
            Place::Here(Arc::new(Local {
                here,
                remotes: Mutex::default(),
            })),
            Observers::default(),
        )
    }
}

impl Host {
    /// Observe confirmed messages from a named session, including on remote hosts.
    pub fn on_message_sent(mut self, observe: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        self.1.sent = Some(Arc::new(observe));
        self
    }

    /// Record the parent ID and machine of a new remote child before returning it.
    pub fn on_remote_start(mut self, observe: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        self.1.started = Some(Arc::new(observe));
        self
    }

    /// This machine, to use the sessions that run. Make it from a [`Here`] to
    /// start sessions and read saved ones too.
    pub fn here() -> Self {
        Here::default().into()
    }

    /// The machine `destination` names for `ssh`, with whatever its config
    /// says about it. `@laptop` is the one that [`share`](crate::share)s its
    /// sessions with this machine as `laptop`, which only lists them and takes
    /// messages for them.
    pub fn ssh(destination: &str) -> Self {
        Self(
            Place::Remote(Remote::named(destination)),
            Observers::default(),
        )
    }

    /// The machine where `command` runs `smelt control --stdio`.
    pub fn through(
        name: impl Into<String>,
        command: impl Fn() -> Command + Send + Sync + 'static,
    ) -> Self {
        Self(
            Place::Remote(Remote::through(name.into(), command)),
            Observers::default(),
        )
    }

    /// What the smelt that runs this command lets it reach, if it gave a key.
    pub fn door() -> Option<Self> {
        Door::from_env().map(|door| Self(Place::Door(door), Observers::default()))
    }

    /// The machine that this one calls `name`, as in [`Host::ssh`]. A `/` leads
    /// on from there.
    pub fn host(&self, name: &str) -> Self {
        let (next, beyond) = match name.split_once('/') {
            Some((next, beyond)) => (next, Some(beyond)),
            None => (name, None),
        };
        let next = Self(
            match &self.0 {
                Place::Here(local) => {
                    let mut remotes = local.remotes.lock().unwrap_or_else(|e| e.into_inner());
                    let remote = remotes.entry(next.to_owned());
                    Place::Remote(remote.or_insert_with(|| Remote::named(next)).clone())
                }
                Place::Door(door) => Place::Door(door.host(next)),
                Place::Remote(remote) => Place::Remote(remote.host(next)),
            },
            self.1.clone(),
        );
        match beyond {
            Some(beyond) => next.host(beyond),
            None => next,
        }
    }

    /// Its name, unless it is the host that everything else is seen from.
    pub fn name(&self) -> Option<String> {
        match &self.0 {
            Place::Here(_) => None,
            Place::Door(door) => door.beyond().map(str::to_owned),
            Place::Remote(remote) => Some(remote.name()),
        }
    }

    /// Whether this is the machine this process runs on.
    pub fn is_here(&self) -> bool {
        match &self.0 {
            Place::Here(_) => true,
            Place::Door(door) => door.beyond().is_none(),
            Place::Remote(_) => false,
        }
    }

    /// The address of its session `id`.
    pub fn address(&self, id: &str) -> String {
        match self.name() {
            Some(name) => format!("{name}/{id}"),
            None => id.to_owned(),
        }
    }

    /// The session at `address`, by its exact ID. Asks nobody.
    pub fn session(&self, address: &str) -> Client {
        match address.rsplit_once('/') {
            Some((name, id)) => Client::on(self.host(name), id),
            None => Client::on(self.clone(), address),
        }
    }

    /// The session at `address`, whose ID may be cut to 8 or more characters.
    pub async fn find(&self, address: &str) -> Result<Client, SessionError> {
        if let Some((name, selector)) = address.rsplit_once('/') {
            return Box::pin(self.host(name).find(selector)).await;
        }
        let id = match &self.0 {
            Place::Here(local) => local::find(&local.here, address).await?,
            // It knows what the command may use, and takes the same.
            Place::Door(_) => address.to_owned(),
            Place::Remote(remote) => remote.find(address).await?,
        };
        Ok(Client::on(self.clone(), id))
    }

    /// Connects to it, for which `ssh` may have to ask the user something. The
    /// connection stays for the requests that follow.
    pub async fn connect(&self) -> Result<(), SessionError> {
        match &self.0 {
            Place::Here(_) | Place::Door(_) => Ok(()),
            Place::Remote(remote) => remote.connect().await,
        }
    }

    /// The sessions that run, and what each of them accepts.
    pub async fn list(&self) -> Result<Inventory, SessionError> {
        match &self.0 {
            Place::Here(_) => local::list(),
            Place::Door(_) => Err(NOT_THROUGH_A_DOOR.into()),
            Place::Remote(remote) => remote.list().await,
        }
    }

    /// Reports the sessions that run as they come, change and go.
    pub fn watch(&self) -> Watch {
        Watch::new(self.clone())
    }

    /// The saved sessions, or those that the session `started_by` started,
    /// newest first.
    pub async fn saved(&self, started_by: Option<&str>) -> Result<Vec<SavedSession>, SessionError> {
        match &self.0 {
            Place::Here(local) => {
                let starter = started_by.map(str::to_owned);
                let list = local::read(&local.here, move |store| store.list(starter.as_deref()));
                list.await
            }
            Place::Door(_) => Err(NOT_THROUGH_A_DOOR.into()),
            Place::Remote(remote) => remote.saved(started_by).await,
        }
    }

    /// The saved sessions whose conversation contains `text`.
    pub async fn search(&self, text: &str) -> Result<Vec<Match>, SessionError> {
        match &self.0 {
            Place::Here(local) => {
                let text = text.to_owned();
                local::read(&local.here, move |store| store.search(&text)).await
            }
            Place::Door(_) => Err(NOT_THROUGH_A_DOOR.into()),
            Place::Remote(remote) => remote.search(text).await,
        }
    }

    /// What all sessions used, deleted ones included, oldest first. The host
    /// adds it up, so even a long time is a short answer.
    pub async fn usage(&self, query: &UsageQuery) -> Result<Vec<UsageGroup>, SessionError> {
        match &self.0 {
            Place::Here(local) => {
                let query = query.clone();
                local::read(&local.here, move |store| store.usage(&query)).await
            }
            Place::Door(_) => Err(NOT_THROUGH_A_DOOR.into()),
            Place::Remote(remote) => remote.usage(query).await,
        }
    }

    /// Starts a session in a process of its own. Returns once it accepts
    /// requests, which a session to resume may do already, and has its task.
    /// Dropping the future before that ends the process it started.
    pub async fn start(&self, mut start: Start) -> Result<Started, SessionError> {
        if let Some(name) = start.take_host()? {
            return Box::pin(self.host(&name).start(start)).await;
        }
        let caller = start.started_by.clone();
        let (host, started) = match &self.0 {
            Place::Here(local) => (self.clone(), local::start(&local.here, start).await?),
            Place::Door(door) => (
                Self(Place::Door(door.end()), self.1.clone()),
                door.start(start).await?,
            ),
            Place::Remote(remote) => {
                let end = Self(Place::Remote(remote.end()), self.1.clone());
                let new = start.resume.is_none();
                let child = remote.start(start).await?;
                if new {
                    if let (Some(observe), Some(parent)) = (self.1.started.clone(), caller.clone())
                    {
                        let name = remote.name();
                        let _ = tokio::task::spawn_blocking(move || observe(&parent, &name)).await;
                    }
                }
                (end, child)
            }
        };
        let wire::Started {
            session,
            submission,
        } = started;
        let mut session = host.session(&session);
        if let Some(caller) = caller {
            session = session.from_session(caller);
        }
        let task = submission.map(|id| session.receipt(id));
        Ok(Started { session, task })
    }

    /// The program to run on a terminal of this machine for `program` to run on
    /// that of the host, where the terminal shows it.
    pub fn program(&self, program: Program) -> Result<Program, SessionError> {
        match &self.0 {
            Place::Here(_) => Ok(program),
            Place::Door(_) => Err(NOT_THROUGH_A_DOOR.into()),
            Place::Remote(remote) => remote.program(program),
        }
    }

    /// Runs `program` on the host without a terminal, for this process to talk
    /// to over its standard input and output.
    pub fn command(&self, program: Program) -> Result<Command, SessionError> {
        match &self.0 {
            Place::Here(_) => program.command(),
            Place::Door(_) => Err(NOT_THROUGH_A_DOOR.into()),
            Place::Remote(remote) => remote.command(program),
        }
    }

    /// Runs the session `id` for the UI in front of it, unless it runs already.
    /// On this machine a new one works in `cwd`, which defaults to the directory
    /// of this process, and gets the launch flags `flags`. Dropping the future
    /// ends the process it started.
    pub async fn show(
        &self,
        id: &str,
        flags: &[OsString],
        cwd: Option<&Path>,
    ) -> Result<(), SessionError> {
        if let Place::Here(local) = &self.0 {
            return local.here.launcher()?.show(id, flags, cwd).await;
        }
        self.start(Start {
            resume: Some(id.to_owned()),
            idle_exit: Some(HOST_IDLE_EXIT.as_secs()),
            ..Start::default()
        })
        .await
        .map(drop)
    }

    /// The session that [`show_new`](Self::show_new) starts under the name `key`.
    pub fn new_session(&self, key: &str) -> Client {
        if let Place::Here(_) = &self.0 {
            return self.session(key);
        }
        let keyed = Start {
            key: Some(key.to_owned()),
            ..Start::default()
        };
        self.session(&keyed.keyed_session().expect("the start has a key"))
    }

    /// Starts [`new_session(key)`](Self::new_session) for the UI in front of it,
    /// like [`show`](Self::show).
    pub async fn show_new(
        &self,
        key: &str,
        flags: &[OsString],
        cwd: Option<&Path>,
    ) -> Result<(), SessionError> {
        if let Place::Here(_) = &self.0 {
            return self.show(key, flags, cwd).await;
        }
        self.start(Start {
            key: Some(key.to_owned()),
            cwd: cwd.map(Path::to_owned),
            idle_exit: Some(HOST_IDLE_EXIT.as_secs()),
            ..Start::default()
        })
        .await
        .map(drop)
    }
}

/// How long a session that a UI started on another machine waits there without
/// work and without anyone showing it. It continues when it is resumed.
pub const HOST_IDLE_EXIT: Duration = Duration::from_secs(60 * 60);

const NOT_THROUGH_A_DOOR: &str = "a sandboxed command may only use the sessions it started";

impl Start {
    /// The machine to start on, which the session to resume may name too.
    pub fn take_host(&mut self) -> Result<Option<String>, SessionError> {
        let resumed = self.resume.as_ref().and_then(|it| it.rsplit_once('/'));
        let Some((name, id)) = resumed else {
            return Ok(self.host.take());
        };
        if self.host.is_some() {
            return Err("the session to resume names its machine; drop host".into());
        }
        let (name, id) = (name.to_owned(), id.to_owned());
        self.resume = Some(id);
        Ok(Some(name))
    }
}

impl Inventory {
    /// The process that runs the session `id`. Its writer lock allows only one.
    pub fn session(
        &self,
        id: &str,
    ) -> Result<Option<&crate::public_status::PublicStatus>, SessionError> {
        let runs = |status: &&crate::public_status::PublicStatus| {
            status.report.session.id == id && !status.report.ending
        };
        if let Some(status) = self.sessions.iter().find(runs) {
            return Ok(Some(status));
        }
        match self.incompatible.iter().any(|other| other.session == id) {
            true => Err(ControlError::Unsupported.into()),
            false => Ok(None),
        }
    }
}

#[cfg(unix)]
#[test]
fn a_program_goes_through_every_machine_on_the_way() {
    let vim = Program {
        argv: vec!["vim".into(), "it's.md".into()],
        cwd: Some("/work".into()),
        env: vec![("A".into(), "b c".into())],
    };
    assert_eq!(Host::here().program(vim.clone()).unwrap(), vim);

    // The first words, the machine and what runs there.
    let ssh = |argv: Vec<String>| {
        let at = argv.iter().position(|word| word == "--").unwrap();
        (
            argv[..2].join(" "),
            argv[at + 1].clone(),
            argv[at + 2].clone(),
        )
    };
    let (first, machine, inner) = ssh(Host::ssh("b").program(vim.clone()).unwrap().argv);
    assert_eq!((&*first, &*machine), ("ssh -t", "b"));
    // What the shells there make of it.
    let shell = |line: &str| {
        let line = line.replace("exec ", "").replace(r#""$SHELL" -lc"#, "echo");
        let output = std::process::Command::new("sh")
            .args(["-c", &line])
            .output();
        String::from_utf8(output.unwrap().stdout).unwrap()
    };
    assert_eq!(
        shell(&inner),
        "cd '/work' && env 'A=b c' 'vim' 'it'\\''s.md'\n"
    );

    let outer = Host::ssh("a").host("b").program(vim).unwrap().argv;
    let (_, machine, outer) = ssh(outer);
    assert_eq!(machine, "a");
    assert!(shell(&outer).starts_with(
        "env 'ssh' '-t' '-o' 'LogLevel=ERROR' '-o' 'ServerAliveInterval=5' '--' 'b' "
    ));

    let custom = Host::through("vm", || Command::new("true"));
    assert!(custom.program(Program::default()).is_err());
    let guest = Host::ssh("a").host("@laptop");
    assert!(guest.program(Program::default()).is_err());
}
