//! Another machine, reached through a command that runs
//! `smelt control --stdio` there, such as `ssh`, or through the connection that
//! it opened to this one. Its name says which, so every request goes one way.
//!
//! The command starts with the first request and again with the first one after
//! it ended, so a link outlives every connection to the machine.
use crate::program::{login_shell, ssh, Program, PIPES, TERMINAL};
use crate::public_status::Inventory;
use crate::reception;
use crate::shared::{Lane, Sharing};
use crate::stream::Stream;
use crate::wire::{self, Envelope, Operation, Reply, Say};
use crate::{
    ControlError, GuestName, Match, SavedSession, SessionError, Start, UsageGroup, UsageQuery,
};
use rpc::ndjson::{Frame, FrameReader, FrameWriter};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use smelt_jsonrpc as rpc;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::{CancellationToken, DropGuard};

/// The error of a host that has too much to do for a request now.
pub(crate) const BUSY: i64 = -32001;
/// How long to wait for why a command ended.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// The newest version of the protocol this one speaks.
pub(crate) const PROTOCOL_VERSION: u64 = 1;
/// Opening a connection may wake a machine or ask for a key's passphrase.
const OPEN: Duration = Duration::from_secs(60);
/// How often to look whether a machine that connected by itself is still there,
/// and how long it may take to answer. One that sleeps does not hang up.
const CHECK: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(10);
/// How long to wait before trying to reach a lost host again.
pub(crate) const RETRY_HOST: Duration = Duration::from_secs(1);
/// The notification with a part of an answer.
pub(crate) const PART: &str = "sessions/part";
/// The parameter of `initialize` that says that this end joins frames in pieces,
/// and the notification of how many bytes of them arrived.
pub(crate) const JOINS: &str = "joins_pieces";
pub(crate) const CONFIRM: &str = "$/received";
/// How many notifications wait for a slow subscriber before it loses the
/// subscription, and follows again from what it has.
const PENDING: usize = 256;

/// A machine at the end of a link, or one that is reached from there.
#[derive(Clone)]
pub(crate) struct Remote {
    link: Arc<Link>,
    /// What the machine at the end of the link calls this one, if it is
    /// another.
    beyond: Option<String>,
}

struct Link {
    name: String,
    way: Way,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
}

/// How to connect to a machine.
enum Way {
    Ssh(Arc<Sharing>),
    Command(Box<dyn Fn() -> Command + Send + Sync>),
    /// Over the connection that the machine opened to this one.
    Reception(GuestName),
    /// It is that connection, and only the machine can open it again.
    Guest,
}

impl Remote {
    /// The machine that connected as `name`, if that is a [`GuestName`], or the
    /// one that `ssh` knows by it.
    pub(crate) fn named(name: &str) -> Self {
        let way = match GuestName::from_address(name) {
            Some(guest) => Way::Reception(guest),
            None => Way::Ssh(Arc::new(Sharing::new(name.to_owned()))),
        };
        Self::new(Link::new(name.to_owned(), way, None))
    }

    pub(crate) fn through(
        name: String,
        command: impl Fn() -> Command + Send + Sync + 'static,
    ) -> Self {
        Self::new(Link::new(name, Way::Command(Box::new(command)), None))
    }

    /// The machine that answers on `input` what `output` asks.
    pub(crate) async fn guest(
        name: String,
        input: impl AsyncRead + Unpin + Send + 'static,
        output: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Result<Self, SessionError> {
        let connection = Connection::new(input, output);
        connection.check(OPEN).await?;
        let connection = Some(Arc::new(connection));
        Ok(Self::new(Link::new(name, Way::Guest, connection)))
    }

    fn new(link: Arc<Link>) -> Self {
        Self { link, beyond: None }
    }

    pub(crate) async fn connect(&self) -> Result<(), SessionError> {
        self.link.connection().await.map(drop)
    }

    /// Returns once the connection to it ends or it no longer answers.
    pub(crate) async fn lost(&self) {
        while let Ok(open) = self.link.connection().await {
            if open.check(ANSWER).await.is_err() {
                return;
            }
            let _ = timeout(CHECK, open.ended.cancelled()).await;
        }
    }

    pub(crate) fn name(&self) -> String {
        match &self.beyond {
            Some(beyond) => format!("{}/{beyond}", self.link.name),
            None => self.link.name.clone(),
        }
    }

    /// The machine that this one calls `name`.
    pub(crate) fn host(&self, name: &str) -> Self {
        Self {
            beyond: Some(match &self.beyond {
                Some(beyond) => format!("{beyond}/{name}"),
                None => name.to_owned(),
            }),
            ..self.clone()
        }
    }

    /// The machine at the end of the link, whose names every answer uses.
    pub(crate) fn end(&self) -> Self {
        Self {
            beyond: None,
            ..self.clone()
        }
    }

    /// The program to run here for `program` to run there.
    pub(crate) fn program(&self, program: Program) -> Result<Program, SessionError> {
        self.over_ssh(&TERMINAL, program)
    }

    /// The command that runs `program` there with pipes.
    pub(crate) fn command(&self, program: Program) -> Result<Command, SessionError> {
        self.over_ssh(&PIPES, program)?.command()
    }

    fn over_ssh(&self, options: &[&str], mut program: Program) -> Result<Program, SessionError> {
        let only_ssh = |name: &str| format!("only ssh runs programs elsewhere, not {name}");
        let Way::Ssh(sharing) = &self.link.way else {
            return Err(only_ssh(&self.link.name).into());
        };
        for name in self.beyond.iter().flat_map(|beyond| beyond.rsplit('/')) {
            if GuestName::from_address(name).is_some() {
                return Err(only_ssh(name).into());
            }
            program = program.over_ssh(options, name)?;
        }
        // The machines on the way know nothing of the sockets here.
        let shared = sharing.options(Lane::Programs);
        program.over_ssh(&with(options, &shared), sharing.destination())
    }

    pub(crate) async fn find(&self, selector: &str) -> Result<String, SessionError> {
        self.ask("sessions/find", json!({"session": selector}), "session")
            .await
    }

    pub(crate) async fn list(&self) -> Result<Inventory, SessionError> {
        answer(self.request("sessions/list", json!({})).await?)
    }

    pub(crate) async fn saved(
        &self,
        started_by: Option<&str>,
    ) -> Result<Vec<SavedSession>, SessionError> {
        self.ask(
            "sessions/saved",
            json!({"started_by": started_by}),
            "sessions",
        )
        .await
    }

    pub(crate) async fn search(&self, text: &str) -> Result<Vec<Match>, SessionError> {
        self.ask("sessions/search", json!({"text": text}), "matches")
            .await
    }

    pub(crate) async fn usage(&self, query: &UsageQuery) -> Result<Vec<UsageGroup>, SessionError> {
        self.ask("sessions/usage_totals", json!(query), "totals")
            .await
    }

    pub(crate) async fn start(&self, start: Start) -> Result<wire::Started, SessionError> {
        answer(self.request("sessions/start", json!(start)).await?)
    }

    pub(crate) async fn call(&self, envelope: Envelope) -> Reply {
        let waits = matches!(envelope.operation, Operation::Wait { .. });
        let (method, params) = parts(envelope)?;
        let method = format!("sessions/{method}");
        if !waits {
            return self.request(&method, params).await;
        }
        // The turn goes on without a connection, so the wait for it does too.
        let mut connection = self.link.connection().await?;
        loop {
            let reply = connection
                .request(&method, self.address(params.clone()))
                .await;
            if reply.is_ok() || !connection.ended.is_cancelled() {
                return reply;
            }
            connection = loop {
                match self.link.connection().await {
                    Ok(open) => break open,
                    Err(_) => sleep(RETRY_HOST).await,
                }
            };
        }
    }

    /// What the operation keeps sending.
    pub(crate) async fn stream(&self, envelope: Envelope) -> Result<Stream, SessionError> {
        let updates = matches!(envelope.operation, Operation::Follow(_));
        let (_, mut params) = parts(envelope)?;
        params[if updates { "updates" } else { "events" }] = true.into();
        Ok(Stream::Remote(self.subscribe(params).await?))
    }

    pub(crate) async fn subscribe(&self, params: Value) -> Result<Subscription, SessionError> {
        let connection = self.link.connection().await?;
        connection.subscribe(self.address(params)).await
    }

    async fn ask<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        field: &str,
    ) -> Result<T, SessionError> {
        answer(self.request(method, params).await?[field].take())
    }

    async fn request(&self, method: &str, params: Value) -> Reply {
        let connection = self.link.connection().await?;
        connection.request(method, self.address(params)).await
    }

    fn address(&self, mut params: Value) -> Value {
        if let Some(beyond) = &self.beyond {
            params["host"] = beyond.as_str().into();
        }
        params
    }
}

/// The method of the operation and its parameters.
fn parts(envelope: Envelope) -> Result<(String, Value), SessionError> {
    let mut params = json!(envelope.operation);
    let fields = params.as_object_mut();
    let method = fields.and_then(|fields| fields.remove("method"));
    let Some(Value::String(method)) = method else {
        return Err("the operation has no name".into());
    };
    params["session"] = envelope.session.into();
    if let Some(caller) = envelope.from {
        params["caller"] = caller.into();
    }
    Ok((method, params))
}

fn with<'a>(options: &[&'a str], shared: &'a [String]) -> Vec<&'a str> {
    let shared = shared.iter().map(String::as_str);
    options.iter().copied().chain(shared).collect()
}

impl Link {
    fn new(name: String, way: Way, connection: Option<Arc<Connection>>) -> Arc<Self> {
        Arc::new(Self {
            name,
            way,
            connection: connection.into(),
        })
    }

    async fn connection(&self) -> Result<Arc<Connection>, SessionError> {
        let mut slot = self.connection.lock().await;
        if let Some(open) = slot.as_ref().filter(|open| !open.ended.is_cancelled()) {
            return Ok(open.clone());
        }
        let open = Arc::new(self.open().await?);
        Ok(slot.insert(open).clone())
    }

    async fn open(&self) -> Result<Connection, SessionError> {
        match &self.way {
            Way::Guest => Err(ControlError::Disconnected.into()),
            Way::Command(command) => run(command()).await,
            Way::Ssh(sharing) => run(bridge_over_ssh(sharing.clone()).await).await,
            Way::Reception(guest) => {
                let Some((input, output)) = reception::connect(guest).await else {
                    let name = &self.name;
                    return Err(format!("{name} is not connected to this machine now").into());
                };
                let connection = Connection::new(input, output);
                connection.check(OPEN).await?;
                Ok(connection)
            }
        }
    }
}

/// The `ssh` that serves the sessions of the machine.
async fn bridge_over_ssh(sharing: Arc<Sharing>) -> Command {
    let known = sharing.clone();
    let shared = tokio::task::spawn_blocking(move || known.options(Lane::Sessions)).await;
    let bridge = login_shell("exec smelt control --stdio");
    let options = with(&PIPES, shared.as_deref().unwrap_or_default());
    let ssh = ssh(&options, sharing.destination(), bridge);
    ssh.command().expect("it has a name")
}

/// A command that runs with pipes. Dropping it ends the command.
pub(crate) struct Piped {
    pub child: Child,
    pub input: ChildStdin,
    pub output: ChildStdout,
    pub errors: JoinHandle<String>,
}

impl Piped {
    pub(crate) fn spawn(mut command: Command) -> Result<Self, SessionError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                let program = command.as_std().get_program().to_string_lossy();
                format!("cannot run {program}: {error}")
            })?;
        Ok(Self {
            input: child.stdin.take().expect("piped"),
            output: child.stdout.take().expect("piped"),
            errors: tokio::spawn(last_errors(child.stderr.take().expect("piped"))),
            child,
        })
    }
}

/// What a command that ends printed last as errors.
pub(crate) async fn last_words(errors: JoinHandle<String>) -> String {
    let printed = timeout(LAST_WORDS, errors).await;
    printed.ok().and_then(Result::ok).unwrap_or_default()
}

/// Reads what a command prints as errors until it ends, since unread ones would
/// block it. Returns the last of them.
async fn last_errors(mut errors: impl AsyncRead + Unpin) -> String {
    const LAST: usize = 64 * 1024;
    let (mut last, mut read) = (Vec::new(), [0; 4096]);
    while let Ok(count @ 1..) = errors.read(&mut read).await {
        last.extend_from_slice(&read[..count]);
        if last.len() > 2 * LAST {
            last.drain(..last.len() - LAST);
        }
    }
    String::from_utf8_lossy(&last).into_owned()
}

/// Talks to what `command` runs.
async fn run(command: Command) -> Result<Connection, SessionError> {
    let Piped {
        mut child,
        input,
        output,
        errors,
    } = Piped::spawn(command)?;
    let connection = Connection::new(output, input);
    let error = match connection.check(OPEN).await {
        Ok(()) => {
            let ended = connection.ended.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = ended.cancelled() => {}
                    _ = child.wait() => {}
                }
            });
            return Ok(connection);
        }
        Err(error) => error,
    };
    // The command knows better why it failed.
    let _ = child.start_kill();
    Err(match last_words(errors).await.trim() {
        "" => error,
        printed => printed.into(),
    })
}

fn answer<T: DeserializeOwned>(value: Value) -> Result<T, SessionError> {
    serde_json::from_value(value).map_err(|error| format!("invalid answer: {error}").into())
}

/// One run of the command. Dropping it ends the command.
struct Connection {
    outgoing: mpsc::UnboundedSender<Value>,
    waiting: Arc<Waiting>,
    sequence: AtomicU64,
    ended: CancellationToken,
    _end: DropGuard,
}

#[derive(Default)]
struct Waiting {
    answers: Mutex<HashMap<u64, Waiter>>,
    subscriptions: Mutex<HashMap<u64, mpsc::Sender<Arrived>>>,
}

/// Who gets an answer.
enum Waiter {
    Caller(oneshot::Sender<Result<Value, rpc::RpcError>>),
    /// A subscription, which asked it as `id`.
    Subscription {
        subscription: u64,
        id: u64,
    },
    /// A subscription, which changed what it follows.
    Change {
        subscription: u64,
    },
}

impl Waiter {
    fn subscription(&self) -> Option<u64> {
        match self {
            Self::Caller(_) => None,
            Self::Subscription { subscription, .. } | Self::Change { subscription } => {
                Some(*subscription)
            }
        }
    }
}

/// What arrives for a subscription.
pub(crate) enum Arrived {
    Notification { method: String, params: Value },
    Part { id: u64, part: Value },
    Answer { id: u64, reply: Reply },
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Connection {
    fn new(
        input: impl AsyncRead + Unpin + Send + 'static,
        output: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Self {
        let (outgoing, mut messages) = mpsc::unbounded_channel::<Value>();
        let waiting = Arc::new(Waiting::default());
        let ended = CancellationToken::new();
        let mut writer = FrameWriter::new("host", output);
        // Login shells may print before smelt does.
        let confirm = outgoing.downgrade();
        let mut reader = FrameReader::agent("host", BufReader::new(input)).joining(move |bytes| {
            if let Some(confirm) = confirm.upgrade() {
                let params = json!({"bytes": bytes});
                let _ = confirm.send(rpc::notification(CONFIRM, params));
            }
        });
        let write = async move {
            while let Some(message) = messages.recv().await {
                if writer.write(&message).await.is_err() {
                    break;
                }
            }
        };
        let routes = waiting.clone();
        let read = async move {
            while let Ok(Some(frame)) = reader.read().await {
                if let Frame::Json(frame) = frame {
                    routes.route(frame);
                }
            }
        };
        let (stop, routes) = (ended.clone(), waiting.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = write => {}
                _ = read => {}
                _ = stop.cancelled() => {}
            }
            // Marked first, so nobody joins a connection that lost its routes.
            stop.cancel();
            lock(&routes.answers).clear();
            lock(&routes.subscriptions).clear();
        });
        Self {
            outgoing,
            waiting,
            sequence: AtomicU64::new(1),
            _end: ended.clone().drop_guard(),
            ended,
        }
    }

    /// Fails unless a smelt that this one understands answers within `limit`.
    async fn check(&self, limit: Duration) -> Result<(), SessionError> {
        let asked = timeout(limit, self.request("initialize", json!({JOINS: true})));
        let host = asked
            .await
            .map_err(|_| "the host did not answer in time")??;
        match host["version"].as_u64() {
            Some(PROTOCOL_VERSION) => Ok(()),
            _ => Err(ControlError::Unsupported.into()),
        }
    }

    async fn request(&self, method: &str, params: Value) -> Reply {
        let id = self.sequence.fetch_add(1, Ordering::Relaxed);
        self.send(id, method, params).await
    }

    async fn send(&self, id: u64, method: &str, params: Value) -> Reply {
        let reply = self.answer(id, method, params).await;
        reply.map_or_else(
            || Err(ControlError::Disconnected.into()),
            |reply| reply.map_err(failure),
        )
    }

    /// What the host answers, or `None` once the connection ended.
    async fn answer(
        &self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Option<Result<Value, rpc::RpcError>> {
        let (reply, answered) = oneshot::channel();
        lock(&self.waiting.answers).insert(id, Waiter::Caller(reply));
        let mut request = Pending {
            connection: self,
            id: Some(id),
        };
        let _ = self.outgoing.send(rpc::request(id, method, params));
        let reply = tokio::select! {
            reply = answered => reply.ok(),
            _ = self.ended.cancelled() => None,
        };
        request.id = None;
        reply
    }

    async fn subscribe(self: &Arc<Self>, params: Value) -> Result<Subscription, SessionError> {
        let id = self.sequence.fetch_add(1, Ordering::Relaxed);
        let (notify, arrivals) = mpsc::channel(PENDING);
        // Its first notification may be right behind the answer.
        lock(&self.waiting.subscriptions).insert(id, notify);
        let subscription = Subscription {
            connection: self.clone(),
            id,
            arrivals,
        };
        match self.answer(id, "sessions/subscribe", params).await {
            None => Err(ControlError::Disconnected.into()),
            // It does not know what this version asks for.
            Some(Err(error)) if error.code == rpc::RpcError::INVALID_PARAMS => {
                Err(ControlError::Unsupported.into())
            }
            Some(reply) => reply.map(|_| subscription).map_err(failure),
        }
    }
}

impl Waiting {
    fn route(&self, frame: Value) {
        match rpc::parse(frame) {
            Some(rpc::Incoming::Response { id, result }) => {
                let waiter = lock(&self.answers).remove(&id);
                match waiter {
                    Some(Waiter::Caller(caller)) => drop(caller.send(result)),
                    // It never reached the session. The follower still knows it,
                    // and says it when it follows again.
                    Some(Waiter::Change { subscription })
                        if result.as_ref().is_err_and(|error| error.code == BUSY) =>
                    {
                        lock(&self.subscriptions).remove(&subscription);
                    }
                    Some(Waiter::Subscription { subscription, id }) => {
                        let reply = result.map_err(failure);
                        self.deliver(subscription, Arrived::Answer { id, reply });
                    }
                    Some(Waiter::Change { .. }) | None => {}
                }
            }
            Some(rpc::Incoming::Notification { method, mut params }) if method == PART => {
                let request = params["request"].as_u64();
                let answers = lock(&self.answers);
                let waiter = request.and_then(|request| answers.get(&request));
                if let Some(&Waiter::Subscription { subscription, id }) = waiter {
                    drop(answers);
                    let part = params["part"].take();
                    self.deliver(subscription, Arrived::Part { id, part });
                }
            }
            Some(rpc::Incoming::Notification { method, params }) => {
                let Some(id) = params["subscription"].as_u64() else {
                    return;
                };
                self.deliver(id, Arrived::Notification { method, params });
            }
            _ => {}
        }
    }

    fn deliver(&self, subscription: u64, arrived: Arrived) {
        let mut subscriptions = lock(&self.subscriptions);
        let Some(notify) = subscriptions.get(&subscription) else {
            return;
        };
        if notify.try_send(arrived).is_err() {
            subscriptions.remove(&subscription);
        }
    }
}

/// The error a host answered with, as its session gave it.
fn failure(error: rpc::RpcError) -> SessionError {
    let details = error.data.clone();
    details
        .and_then(|details| serde_json::from_value(details).ok())
        .unwrap_or_else(|| SessionError::Message(error.to_string()))
}

/// A request whose caller may stop waiting for the answer.
struct Pending<'a> {
    connection: &'a Connection,
    id: Option<u64>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            lock(&self.connection.waiting.answers).remove(&id);
            let cancel = rpc::notification("$/cancelRequest", json!({"id": id}));
            let _ = self.connection.outgoing.send(cancel);
        }
    }
}

/// What arrives until the host closes it, the connection ends or they are
/// read too slowly.
pub(crate) struct Subscription {
    connection: Arc<Connection>,
    id: u64,
    arrivals: mpsc::Receiver<Arrived>,
}

impl Subscription {
    pub(crate) async fn next(&mut self) -> Option<Arrived> {
        self.arrivals.recv().await
    }

    /// Says something to the session it follows.
    pub(crate) fn say(&self, say: Say) {
        let connection = &self.connection;
        if let Say::Forget { id: forgotten } = say {
            let mut answers = lock(&connection.waiting.answers);
            let request = answers.iter().find_map(|(request, waiter)| match waiter {
                Waiter::Subscription { subscription, id } => {
                    (*subscription == self.id && *id == forgotten).then_some(*request)
                }
                _ => None,
            });
            if let Some(request) = request {
                answers.remove(&request);
                let cancel = rpc::notification("$/cancelRequest", json!({"id": request}));
                let _ = connection.outgoing.send(cancel);
            }
            return;
        }
        let request = connection.sequence.fetch_add(1, Ordering::Relaxed);
        let subscription = self.id;
        let waiter = match say {
            Say::Act { id, .. } => Waiter::Subscription { subscription, id },
            _ => Waiter::Change { subscription },
        };
        lock(&connection.waiting.answers).insert(request, waiter);
        let mut params = json!(say);
        let name = params["say"].take();
        let method = format!("sessions/{}", name.as_str().unwrap_or_default());
        params["subscription"] = self.id.into();
        let _ = connection
            .outgoing
            .send(rpc::request(request, &method, params));
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.connection.waiting.subscriptions).remove(&self.id);
        lock(&self.connection.waiting.answers)
            .retain(|_, waiter| waiter.subscription() != Some(self.id));
        let id = self.connection.sequence.fetch_add(1, Ordering::Relaxed);
        let params = json!({"subscription": self.id});
        let request = rpc::request(id, "sessions/unsubscribe", params);
        let _ = self.connection.outgoing.send(request);
    }
}
