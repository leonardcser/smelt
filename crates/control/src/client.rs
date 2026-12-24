//! The CLI and the stdio bridge route through the same local discovery and
//! request path. Neither loads the project's config or opens its session store.
use super::{
    wire::{Envelope, Reply},
    ModeInfo, ModelInfo, Operation, Page, Permissions, ProviderInfo, Snapshot, SubmissionId,
    SubmissionInfo, SubmissionState, TurnAnswer, Usage, View,
};
use crate::public_status::{read_all_statuses, Inventory, PublicStatus};
use crate::{ControlError, Door, Launcher, SessionChange, SessionError, Start};
use rpc::ndjson::{Frame, FrameReader, FrameWriter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use smelt_jsonrpc as rpc;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The sessions that accept control. Whether an incompatible process does is
/// unknown.
pub fn list() -> Result<Inventory, String> {
    let mut inventory = messageable()?;
    inventory.sessions.retain(|s| s.report.control.is_some());
    Ok(inventory)
}

/// The sessions other agents can send messages, whether or not they accept
/// control.
pub fn reachable() -> Result<Vec<PublicStatus>, String> {
    Ok(messageable()?.sessions)
}

fn messageable() -> Result<Inventory, String> {
    let mut inventory = read_all_statuses().map_err(|e| e.to_string())?;
    inventory.sessions.retain(|s| s.report.messages);
    Ok(inventory)
}

/// The process that owns the session named by `id`. The session's writer lock
/// allows only one.
fn owner(id: &str) -> Result<PublicStatus, SessionError> {
    let Inventory {
        sessions,
        incompatible,
    } = messageable()?;
    if let Some(status) = sessions.into_iter().find(|s| s.report.session.id == id) {
        return Ok(status);
    }
    Err(if incompatible.iter().any(|other| other.session == id) {
        ControlError::Unsupported.into()
    } else {
        ControlError::UnknownSession.into()
    })
}

async fn ask_owner(
    pid: u32,
    envelope: Envelope,
) -> Result<(Value, crate::socket::Reader), SessionError> {
    let path = crate::socket::path(pid)?;
    let waits = envelope.operation.waits_for_completion();
    crate::socket::exchange(&path, &json!(envelope), waits).await
}

/// The ID that starts with `selector`.
fn resolve(selector: &str) -> Result<String, SessionError> {
    let Inventory {
        sessions,
        incompatible,
    } = list()?;
    let mut matches = sessions
        .into_iter()
        .map(|s| s.report.session.id)
        .chain(incompatible.into_iter().map(|other| other.session))
        .filter(|id| selector.len() >= 8 && id.starts_with(selector));
    let id = matches.next().ok_or(ControlError::UnknownSession)?;
    if matches.next().is_some() {
        return Err("ambiguous session; use more of its ID".into());
    }
    Ok(id)
}

/// The exact ID of the session named by `selector`, if it runs and accepts
/// control. Fails if it runs on a version that this one cannot talk to.
pub fn running(selector: &str) -> Result<Option<String>, SessionError> {
    let owned = resolve(selector).and_then(|id| owner(&id));
    match owned {
        Ok(status) => Ok(Some(status.report.session.id)),
        Err(SessionError::Control(ControlError::UnknownSession)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The exact ID of the running session named by `selector` that another
/// terminal can show, if there is one.
pub fn attachable(selector: &str) -> Result<Option<String>, SessionError> {
    let mut inventory = read_all_statuses().map_err(|e| e.to_string())?;
    inventory.sessions.retain(|s| s.report.attachable);
    let mut matches = inventory
        .sessions
        .into_iter()
        .map(|s| s.report.session.id)
        .filter(|id| id == selector || (selector.len() >= 8 && id.starts_with(selector)));
    let id = matches.next();
    if matches.next().is_some() {
        return Err("ambiguous session; use more of its ID".into());
    }
    Ok(id)
}

/// Shows the running `session` in the terminal of this process, which `env`
/// describes. Returns the link to it, or `None` when it does not run.
#[cfg(unix)]
pub async fn attach(
    session: &str,
    env: Vec<(String, String)>,
) -> Result<Option<std::os::unix::net::UnixStream>, SessionError> {
    let statuses = read_all_statuses().map_err(|e| e.to_string())?.sessions;
    let Some(owner) = statuses
        .into_iter()
        .find(|s| s.report.attachable && s.report.session.id == session)
    else {
        return Ok(None);
    };
    let envelope = Envelope {
        session: session.to_owned(),
        from: None,
        operation: Operation::Attach(crate::window::Attach {
            pid: std::process::id(),
            env,
        }),
    };
    let stream = match ask_owner(owner.pid, envelope).await {
        Ok((_, reader)) => reader.into_inner().into_inner(),
        Err(SessionError::Control(ControlError::UnknownSession | ControlError::Disconnected)) => {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    crate::window::send_stdio(&stream)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(stream.into_std().map_err(|e| e.to_string())?))
}

/// Answers what [`Operation::reads_saved`] allows from storage, off the async
/// threads. It answers [`ControlError::TurnRunning`] while an owner this
/// process cannot reach still works on what was asked for.
#[derive(Clone)]
pub struct Saved(Arc<ReadSaved>);

type ReadSaved = dyn Fn(&str, Operation) -> Reply + Send + Sync;

impl Saved {
    pub fn new(read: impl Fn(&str, Operation) -> Reply + Send + Sync + 'static) -> Self {
        Self(Arc::new(read))
    }

    async fn read(&self, session: &str, operation: Operation) -> Reply {
        let (read, session) = (Arc::clone(&self.0), session.to_owned());
        tokio::task::spawn_blocking(move || read(&session, operation))
            .await
            .map_err(|error| SessionError::Message(error.to_string()))?
    }
}

/// How long an owner may take to start or stop accepting requests while it
/// holds the session.
const HANDOVER: Duration = Duration::from_secs(2);

/// A session by its ID, whichever local process has it open. Requests find it
/// again after a restart; they never reach another session. With [`Saved`],
/// its results stay readable while nobody has it open.
#[derive(Clone)]
pub struct Client {
    session: String,
    from: Option<String>,
    saved: Option<Saved>,
    door: Option<Door>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("session", &self.session)
            .field("from", &self.from)
            .field("saved", &self.saved.is_some())
            .finish()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    pub desc: Option<String>,
    pub args: Vec<String>,
    pub busy: String,
    pub headless: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Request {
    Tool {
        request: String,
        tool: String,
        args: std::collections::HashMap<String, Value>,
        provider: Option<String>,
        access: protocol::Access,
    },
    Change {
        request: String,
        operation: Value,
    },
}

impl Request {
    pub fn id(&self) -> &str {
        match self {
            Self::Tool { request, .. } | Self::Change { request, .. } => request,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Decision {
    Accepted { accepted: bool },
    Pending(Request),
}

/// One submission to one session. Dropping this or a waiter never cancels work.
#[derive(Clone, Debug)]
pub struct Receipt {
    client: Client,
    admission: Submission,
}

impl Receipt {
    pub fn id(&self) -> &SubmissionId {
        &self.admission.submission
    }
    pub fn acknowledgement(&self) -> &Submission {
        &self.admission
    }
    pub fn session(&self) -> &str {
        self.client.session()
    }
    pub async fn state(&self) -> Result<SubmissionState, SessionError> {
        self.client.submission(self.id().as_str()).await
    }
    pub async fn wait(&self) -> Result<TurnAnswer, SessionError> {
        self.client.wait(self.id().as_str()).await
    }
    pub async fn cancel(&self) -> Result<Decision, SessionError> {
        self.client.withdraw(self.id().as_str()).await
    }
}

/// The exact identity is never the caller's reusable retry key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Submission {
    pub submission: SubmissionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub accepted: bool,
}

impl Client {
    pub fn connect(selector: &str) -> Result<Self, SessionError> {
        Ok(Self::new(resolve(selector)?))
    }

    /// A session by its exact ID, as [`reachable`] lists it.
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            from: None,
            saved: None,
            door: None,
        }
    }

    /// A session that this command started through `door`, by its ID or 8 or
    /// more characters of it.
    pub fn through(door: Door, session: impl Into<String>) -> Self {
        Self {
            door: Some(door),
            ..Self::new(session)
        }
    }

    /// Name the session that asks. Submissions keep the name as a label.
    pub fn from_session(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Read results from `saved` while the session has no reachable owner.
    pub fn with_saved(mut self, saved: Saved) -> Self {
        self.saved = Some(saved);
        self
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub async fn status(&self) -> Result<Snapshot, SessionError> {
        self.invoke(Operation::Get).await
    }
    pub async fn models(&self) -> Result<Vec<ModelInfo>, SessionError> {
        self.invoke(Operation::Models).await
    }
    pub async fn modes(&self) -> Result<Vec<ModeInfo>, SessionError> {
        self.invoke(Operation::Modes).await
    }
    pub async fn providers(&self) -> Result<Vec<ProviderInfo>, SessionError> {
        self.invoke(Operation::Providers).await
    }
    pub async fn usage(&self, refresh: Option<String>) -> Result<Usage, SessionError> {
        self.invoke(Operation::Usage { refresh }).await
    }
    pub async fn permissions(&self) -> Result<Permissions, SessionError> {
        self.invoke(Operation::Permissions).await
    }
    pub async fn submissions(&self) -> Result<Vec<SubmissionInfo>, SessionError> {
        self.invoke(Operation::Submissions).await
    }
    /// Read a finished turn, regardless of which frontend started it.
    pub async fn turn(&self, turn: u64) -> Result<crate::TurnRecord, SessionError> {
        self.invoke(Operation::Turn { turn }).await
    }
    /// Reconcile after a disconnect. Check `expired_through` before advancing.
    pub async fn turns(&self, after: u64, limit: usize) -> Result<crate::TurnPage, SessionError> {
        self.invoke(Operation::Turns { after, limit }).await
    }
    pub async fn stop(&self) -> Result<Decision, SessionError> {
        self.invoke(Operation::Stop).await
    }
    pub async fn restart(&self) -> Result<Decision, SessionError> {
        self.invoke(Operation::Restart).await
    }

    pub fn watch(&self) -> Watch {
        let mut watch = watch();
        watch.session = Some(self.session.clone());
        watch
    }

    pub async fn events(&self) -> Result<EventStream, SessionError> {
        let (_, reader) = self.exchange(Operation::Events).await?;
        Ok(EventStream {
            session: self.session.clone(),
            reader,
        })
    }

    async fn exchange(
        &self,
        operation: Operation,
    ) -> Result<(Value, super::socket::Reader), SessionError> {
        let owner = owner(&self.session)?;
        // An owner that only takes messages answers for nothing it saved.
        if operation.reads_saved() && owner.report.control.is_none() {
            return Err(ControlError::UnknownSession.into());
        }
        ask_owner(owner.pid, self.envelope(operation)).await
    }

    fn envelope(&self, operation: Operation) -> Envelope {
        Envelope {
            session: self.session.clone(),
            operation,
            from: self.from.clone(),
        }
    }

    /// Ask the owner, which every operation but a saved read needs.
    async fn live(&self, operation: Operation) -> Reply {
        self.exchange(operation).await.map(|(value, _)| value)
    }

    /// Run one operation, however the session can answer it now.
    pub async fn call(&self, operation: Operation) -> Reply {
        if let Some(door) = &self.door {
            return door.call(self.envelope(operation)).await;
        }
        let Some(saved) = self.saved.as_ref().filter(|_| operation.reads_saved()) else {
            return self.live(operation).await;
        };
        let waits = matches!(operation, Operation::Wait { .. });
        let deadline = tokio::time::Instant::now() + HANDOVER;
        loop {
            match self.live(operation.clone()).await {
                // Nobody answers for the session, its owner just ended, or it
                // runs another version of smelt.
                Err(SessionError::Control(
                    ControlError::UnknownSession
                    | ControlError::Disconnected
                    | ControlError::Unsupported,
                )) => {}
                reply => return reply,
            }
            match saved.read(&self.session, operation.clone()).await {
                Err(SessionError::Control(ControlError::TurnRunning))
                    if waits && tokio::time::Instant::now() < deadline => {}
                reply => return reply,
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn invoke<T: serde::de::DeserializeOwned>(
        &self,
        operation: Operation,
    ) -> Result<T, SessionError> {
        serde_json::from_value(self.call(operation).await?)
            .map_err(|e| SessionError::Message(format!("invalid session response: {e}")))
    }

    pub async fn messages(
        &self,
        view: View,
        limit: usize,
        before: Option<String>,
    ) -> Result<Page, SessionError> {
        self.invoke(Operation::Messages {
            view,
            limit,
            before,
        })
        .await
    }
    pub async fn last(&self) -> Result<Option<String>, SessionError> {
        self.invoke(Operation::Last).await
    }
    pub async fn ask(&self, text: impl Into<String>) -> Result<String, SessionError> {
        self.invoke(Operation::Ask { text: text.into() }).await
    }
    /// Tell the model what the agent `from` says. It reads the message in the
    /// running turn or starts one, and knows it does not come from the user.
    pub async fn message(
        &self,
        from: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<Decision, SessionError> {
        self.invoke(Operation::Message {
            from: from.into(),
            text: text.into(),
        })
        .await
    }
    /// Wait only for admission, not for the turn to finish.
    pub async fn submit(&self, text: impl Into<String>) -> Result<Receipt, SessionError> {
        self.admit(text.into(), None).await
    }

    /// Retrying the same key and text returns the same receipt while retained.
    pub async fn submit_keyed(
        &self,
        text: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<Receipt, SessionError> {
        self.admit(text.into(), Some(key.into())).await
    }

    async fn admit(&self, text: String, key: Option<String>) -> Result<Receipt, SessionError> {
        let admission = self
            .invoke(Operation::Send {
                text,
                key,
                wait: false,
            })
            .await?;
        Ok(Receipt {
            client: self.clone(),
            admission,
        })
    }

    /// Follow an earlier submission without sending another prompt.
    pub fn receipt(&self, id: SubmissionId) -> Receipt {
        Receipt {
            client: self.clone(),
            admission: Submission {
                submission: id,
                key: None,
                accepted: true,
            },
        }
    }
    pub async fn send(&self, text: impl Into<String>) -> Result<TurnAnswer, SessionError> {
        self.invoke(Operation::Send {
            text: text.into(),
            key: None,
            wait: true,
        })
        .await
    }
    pub async fn submission(&self, id: &str) -> Result<SubmissionState, SessionError> {
        self.invoke(Operation::Submission {
            submission: id.to_owned(),
        })
        .await
    }
    pub async fn wait(&self, id: &str) -> Result<TurnAnswer, SessionError> {
        self.invoke(Operation::Wait {
            submission: id.to_owned(),
        })
        .await
    }
    pub async fn withdraw(&self, id: &str) -> Result<Decision, SessionError> {
        self.invoke(Operation::Withdraw {
            submission: id.to_owned(),
        })
        .await
    }
    pub async fn steer(
        &self,
        turn: u64,
        text: impl Into<String>,
    ) -> Result<Decision, SessionError> {
        self.invoke(Operation::Steer {
            turn,
            text: text.into(),
        })
        .await
    }
    pub async fn cancel(&self, turn: u64) -> Result<Decision, SessionError> {
        self.invoke(Operation::Cancel { turn }).await
    }
    pub async fn commands(&self) -> Result<Vec<CommandInfo>, SessionError> {
        self.invoke(Operation::Commands).await
    }
    pub async fn run(&self, command: String, args: Vec<String>) -> Result<Decision, SessionError> {
        self.invoke(Operation::Run { command, args }).await
    }
    pub async fn change(&self, change: SessionChange) -> Result<Decision, SessionError> {
        self.invoke(Operation::Change(change)).await
    }
    pub async fn requests(&self) -> Result<Vec<Request>, SessionError> {
        self.invoke(Operation::Requests).await
    }
    /// Decide the request with ID `request`. The approver makes `signature`
    /// with [`sign`](super::sign), so its key can stay on another machine.
    pub async fn answer(
        &self,
        request: impl Into<String>,
        allow: bool,
        signature: impl Into<String>,
    ) -> Result<Decision, SessionError> {
        self.invoke(Operation::Answer {
            request: request.into(),
            allow,
            signature: signature.into(),
        })
        .await
    }
}

/// Requests that may take long leave room for short ones, such as
/// cancellation and tool decisions.
const MAX_WAITING: usize = 60;

fn busy() -> rpc::RpcError {
    rpc::RpcError::new(-32001, "too many outstanding requests")
}

fn failure(err: SessionError) -> rpc::RpcError {
    let mut error = rpc::RpcError::new(-32000, err.to_string());
    error.data = err.details();
    error
}

async fn call(
    saved: Saved,
    launcher: &Launcher,
    method: &str,
    mut params: Value,
    outstanding: usize,
) -> Result<Value, rpc::RpcError> {
    use rpc::RpcError;
    match method {
        "initialize" => {
            return Ok(json!({
                "version": 1,
                "smelt": env!("CARGO_PKG_VERSION"),
                "methods": Operation::methods().chain(["start"]).collect::<Vec<_>>(),
            }))
        }
        "sessions/list" => return Ok(json!(list().map_err(|e| RpcError::new(-32000, e))?)),
        "sessions/start" => {
            if outstanding >= MAX_WAITING {
                return Err(busy());
            }
            let start: Start = serde_json::from_value(params)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            return Ok(json!(launcher.start(start).await.map_err(failure)?));
        }
        _ => {}
    }
    let session = params
        .as_object_mut()
        .and_then(|fields| fields.remove("session"));
    let op = method
        .strip_prefix("sessions/")
        .and_then(|name| Operation::parse(name, params))
        .ok_or_else(|| RpcError::method_not_found(method))?
        .map_err(RpcError::invalid_params)?;
    let Some(Value::String(session)) = session else {
        return Err(RpcError::invalid_params("expected a session ID"));
    };
    if outstanding >= MAX_WAITING && op.waits_for_completion() {
        return Err(busy());
    }
    Client::new(session)
        .with_saved(saved)
        .call(op)
        .await
        .map_err(failure)
}

pub struct EventStream {
    session: String,
    reader: super::socket::Reader,
}

impl EventStream {
    pub async fn next(&mut self) -> Result<Option<super::LiveEvent>, String> {
        loop {
            let value = match self.reader.read().await? {
                Some(Frame::Json(value)) => value,
                Some(Frame::Malformed) => return Err("invalid session event".into()),
                None => return Ok(None),
            };
            // A newer owner may report events this version does not know.
            if let Ok(event) = serde_json::from_value::<super::Event>(value) {
                return Ok(Some(super::LiveEvent {
                    session: self.session.clone(),
                    event,
                }));
            }
        }
    }
}

/// A coalescing inventory shared by `session watch` and RPC subscriptions.
pub struct Watch {
    session: Option<String>,
    tick: tokio::time::Interval,
    last: Option<Inventory>,
}

pub fn watch() -> Watch {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Watch {
        tick,
        last: None,
        session: None,
    }
}

impl Watch {
    pub async fn changed(&mut self) -> Result<&Inventory, String> {
        loop {
            self.tick.tick().await;
            let mut current = list()?;
            if let Some(session) = &self.session {
                current.sessions.retain(|s| s.report.session.id == *session);
                current.incompatible.retain(|s| s.session == *session);
            }
            if self.last.as_ref() != Some(&current) {
                return Ok(self.last.insert(current));
            }
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Subscribe {
    session: Option<String>,
    events: bool,
}

enum Subscription {
    Inventory(Watch),
    Events(EventStream),
}

impl Subscription {
    async fn open(params: Value) -> Result<Self, rpc::RpcError> {
        let params: Subscribe = if params.is_null() {
            Subscribe::default()
        } else {
            serde_json::from_value(params)
                .map_err(|e| rpc::RpcError::invalid_params(e.to_string()))?
        };
        let Some(session) = params.session else {
            if params.events {
                return Err(rpc::RpcError::invalid_params("events require a session"));
            }
            return Ok(Self::Inventory(watch()));
        };
        owner(&session).map_err(failure)?;
        let client = Client::new(session);
        if params.events {
            Ok(Self::Events(client.events().await.map_err(failure)?))
        } else {
            Ok(Self::Inventory(client.watch()))
        }
    }

    /// The next notification, and whether it is the last.
    async fn next(&mut self) -> (&'static str, Value, bool) {
        let closed = |error: Option<String>| ("sessions/closed", json!({"error": error}), true);
        match self {
            Self::Inventory(watch) => match watch.changed().await {
                Ok(inventory) => ("sessions/changed", json!(inventory), false),
                Err(error) => closed(Some(error)),
            },
            Self::Events(stream) => match stream.next().await {
                Ok(Some(event)) => ("sessions/event", json!(event), false),
                result => closed(result.err()),
            },
        }
    }
}

async fn write_response(
    writer: &mut FrameWriter<impl tokio::io::AsyncWrite + Unpin>,
    message: &Value,
) -> Result<(), String> {
    writer
        .write_or_else(message, || {
            rpc::response(
                &message["id"],
                Err(failure(ControlError::ResponseTooLarge.into())),
            )
        })
        .await
}

#[tokio::test]
async fn oversized_rpc_response_preserves_id_and_following_calls() {
    let mut bytes = Vec::new();
    let mut writer = FrameWriter::new("test", &mut bytes);
    let id = json!("first");
    let large = rpc::response(&id, Ok(Value::String("\0".repeat(3 * 1024 * 1024))));
    write_response(&mut writer, &large).await.unwrap();
    let next = rpc::response(&json!(2), Ok(json!(true)));
    write_response(&mut writer, &next).await.unwrap();
    let mut reader = FrameReader::new("test", bytes.as_slice());
    let Some(Frame::Json(error)) = reader.read().await.unwrap() else {
        panic!("missing error")
    };
    assert_eq!(error["id"], id);
    assert_eq!(error["error"]["data"]["kind"], "response_too_large");
    assert_eq!(reader.read().await.unwrap(), Some(Frame::Json(next)));
}

/// A request that still runs. Cancelling it also drops what it already queued.
struct Running {
    sequence: u64,
    cancel: CancellationToken,
    subscription: bool,
}

struct Outbox {
    messages: mpsc::Sender<(CancellationToken, Value)>,
    cancel: CancellationToken,
}

impl Outbox {
    /// False once the bridge stops writing.
    async fn send(&self, message: Value) -> bool {
        let message = (self.cancel.clone(), message);
        self.messages.send(message).await.is_ok()
    }
}

/// Answers requests from one controller. They run side by side, and a
/// subscription is a request that keeps notifying until it is cancelled.
pub async fn stdio(saved: Saved, launcher: Launcher) -> Result<(), String> {
    let mut reader = FrameReader::new("controller", tokio::io::BufReader::new(tokio::io::stdin()));
    let mut writer = FrameWriter::new("controller", tokio::io::stdout());
    let (messages, mut outgoing) = mpsc::channel::<(CancellationToken, Value)>(16);
    let mut tasks = tokio::task::JoinSet::new();
    let mut running = HashMap::<String, Running>::new();
    let mut sequence = 0;
    loop {
        let frame = tokio::select! {
            Some((cancel, message)) = outgoing.recv() => {
                if !cancel.is_cancelled() {
                    write_response(&mut writer, &message).await?;
                }
                continue;
            }
            Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                // A controller may have reused the ID of an answered request.
                if let Ok((key, sequence)) = done {
                    if running.get(&key).is_some_and(|r| r.sequence == sequence) {
                        running.remove(&key);
                    }
                }
                continue;
            }
            frame = reader.read() => frame?,
        };
        let refusal = match frame {
            None => {
                // A pipe can close after writing its last request. Flush short
                // operations, but never keep a disconnected bridge alive for
                // a turn blocked on a permission decision.
                drop(messages);
                for request in running.values().filter(|request| request.subscription) {
                    request.cancel.cancel();
                }
                return tokio::time::timeout(Duration::from_secs(6), async {
                    while let Some((cancel, message)) = outgoing.recv().await {
                        if !cancel.is_cancelled() {
                            write_response(&mut writer, &message).await?;
                        }
                    }
                    Ok(())
                })
                .await
                .map_err(|_| "input closed with outstanding requests")?;
            }
            Some(Frame::Malformed) => {
                rpc::response(&Value::Null, Err(rpc::RpcError::new(-32700, "parse error")))
            }
            Some(Frame::Json(value)) => match rpc::parse(value) {
                Some(rpc::Incoming::Request { id, method, params }) => {
                    let outstanding = tasks.len();
                    if method == "sessions/unsubscribe" {
                        let ended = running.remove(&params["subscription"].to_string());
                        if let Some(request) = &ended {
                            request.cancel.cancel();
                        }
                        rpc::response(&id, Ok(json!({"unsubscribed": ended.is_some()})))
                    } else if outstanding >= 64 {
                        rpc::response(&id, Err(busy()))
                    } else {
                        sequence += 1;
                        let (key, subscription) = (id.to_string(), method == "sessions/subscribe");
                        let cancel = CancellationToken::new();
                        let request = Running {
                            sequence,
                            cancel: cancel.clone(),
                            subscription,
                        };
                        let (messages, done) = (messages.clone(), (key.clone(), sequence));
                        let (saved, launcher) = (saved.clone(), launcher.clone());
                        tasks.spawn(async move {
                            let out = Outbox {
                                messages,
                                cancel: cancel.clone(),
                            };
                            let work = async {
                                if subscription {
                                    return subscribe(id, params, outstanding, &out).await;
                                }
                                let result =
                                    call(saved, &launcher, &method, params, outstanding).await;
                                out.send(rpc::response(&id, result)).await;
                            };
                            cancel.run_until_cancelled(work).await;
                            done
                        });
                        running.insert(key, request);
                        continue;
                    }
                }
                Some(rpc::Incoming::Notification { method, params })
                    if method == "$/cancelRequest" =>
                {
                    let Some(request) = running.remove(&params["id"].to_string()) else {
                        continue;
                    };
                    request.cancel.cancel();
                    rpc::response(
                        &params["id"],
                        Err(rpc::RpcError::new(-32800, "request cancelled")),
                    )
                }
                Some(rpc::Incoming::Invalid) => rpc::response(
                    &Value::Null,
                    Err(rpc::RpcError::new(-32600, "invalid request")),
                ),
                _ => continue,
            },
        };
        write_response(&mut writer, &refusal).await?;
    }
}

/// Notifications name their subscription by the request that opened it.
async fn subscribe(id: Value, params: Value, outstanding: usize, out: &Outbox) {
    let opened = if outstanding >= MAX_WAITING {
        Err(busy())
    } else {
        Subscription::open(params).await
    };
    let (mut subscription, answer) = match opened {
        Ok(subscription) => (Some(subscription), Ok(json!({"subscription": id}))),
        Err(error) => (None, Err(error)),
    };
    if !out.send(rpc::response(&id, answer)).await {
        return;
    }
    while let Some(stream) = &mut subscription {
        let (method, mut params, last) = stream.next().await;
        params["subscription"] = id.clone();
        if !out.send(rpc::notification(method, params)).await || last {
            return;
        }
    }
}
