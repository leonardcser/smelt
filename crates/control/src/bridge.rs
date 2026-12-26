//! Serves the sessions of a host over JSON-RPC, to a client on any machine.
use crate::outbox::{Outbox, Queue};
use crate::remote::{CONFIRM, JOINS, PART, PROTOCOL_VERSION};
use crate::wire::{wanted, Following, Operation, Say, Started, Watched};
use crate::{
    follow::Doing, Answered, Client, ControlError, EventStream, Follow, FollowHandle, Followed,
    Host, SessionError, Start, UsageQuery, Viewer, Watch,
};
use protocol::feed::{Cursor, Earlier, Place, Update, Wanted};
use rpc::ndjson::{Frame, FrameReader, FrameWriter};
use serde::Deserialize;
use serde_json::{json, Value};
use smelt_jsonrpc as rpc;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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

/// Reads parameters that may all be left out.
fn optional<T: Default + serde::de::DeserializeOwned>(params: Value) -> Result<T, rpc::RpcError> {
    if params.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(params).map_err(|e| rpc::RpcError::invalid_params(e.to_string()))
}

/// Takes a text parameter that any method may have.
fn text(params: &mut Value, name: &str) -> Result<Option<String>, rpc::RpcError> {
    match params
        .as_object_mut()
        .and_then(|fields| fields.remove(name))
    {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(rpc::RpcError::invalid_params(format!(
            "{name} is not a string"
        ))),
    }
}

/// The machine that the parameters are about.
fn target(host: &Host, params: &mut Value) -> Result<Host, rpc::RpcError> {
    let name = text(params, "host")?;
    Ok(name.map_or_else(|| host.clone(), |name| host.host(&name)))
}

/// What a controller may ask for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grant {
    Everything,
    /// Only which sessions run here, and to give them messages from agents.
    Messages,
}

impl Grant {
    pub(crate) fn has(self, method: &str) -> bool {
        match self {
            Self::Everything => true,
            Self::Messages => matches!(method, "initialize" | "sessions/list" | "sessions/message"),
        }
    }

    /// Fails for what the controller may not do.
    fn check(self, method: &str, params: &Value) -> Result<(), rpc::RpcError> {
        // This machine may reach others, which nobody shared.
        let leads_on = || {
            let session = params["session"].as_str().unwrap_or_default();
            !params["host"].is_null() || session.contains('/')
        };
        if self.has(method) && (self == Self::Everything || !leads_on()) {
            return Ok(());
        }
        let refused = "this machine only lists its own sessions and takes messages for them";
        Err(rpc::RpcError::new(-32000, refused))
    }
}

/// What a host answers besides its sessions.
const METHODS: [&str; 6] = ["find", "list", "saved", "search", "start", "usage_totals"];

async fn call(
    host: &Host,
    grant: Grant,
    method: &str,
    mut params: Value,
    outstanding: usize,
) -> Result<Value, rpc::RpcError> {
    use rpc::RpcError;
    let host = target(host, &mut params)?;
    let missing = |name: &str| RpcError::invalid_params(format!("expected {name}"));
    match method {
        "initialize" => {
            return Ok(json!({
                "version": PROTOCOL_VERSION,
                "smelt": env!("CARGO_PKG_VERSION"),
                "methods": Operation::methods()
                    .chain(METHODS)
                    .filter(|name| grant.has(&format!("sessions/{name}")))
                    .collect::<Vec<_>>(),
            }))
        }
        "sessions/list" => return Ok(json!(host.list().await.map_err(failure)?)),
        "sessions/saved" => {
            let starter = text(&mut params, "started_by")?;
            let saved = host.saved(starter.as_deref()).await.map_err(failure)?;
            return Ok(json!({ "sessions": saved }));
        }
        "sessions/search" => {
            let wanted = text(&mut params, "text")?.ok_or_else(|| missing("text"))?;
            let matches = host.search(&wanted).await.map_err(failure)?;
            return Ok(json!({ "matches": matches }));
        }
        "sessions/usage_totals" => {
            let query: UsageQuery = optional(params)?;
            let totals = host.usage(&query).await.map_err(failure)?;
            return Ok(json!({ "totals": totals }));
        }
        "sessions/start" => {
            if outstanding >= MAX_WAITING {
                return Err(busy());
            }
            let start: Start = serde_json::from_value(params)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            let started = host.start(start).await.map_err(failure)?;
            return Ok(json!(Started::from(started)));
        }
        _ => {}
    }
    let session = text(&mut params, "session")?;
    if method == "sessions/find" {
        let session = session.ok_or_else(|| missing("a session"))?;
        let found = host.find(&session).await.map_err(failure)?;
        return Ok(json!({ "session": found.session() }));
    }
    let caller = text(&mut params, "caller")?;
    let op = method
        .strip_prefix("sessions/")
        .and_then(|name| Operation::parse(name, params))
        .ok_or_else(|| RpcError::method_not_found(method))?
        .map_err(RpcError::invalid_params)?;
    let mut client = host.session(&session.ok_or_else(|| missing("a session ID"))?);
    if let Some(caller) = caller {
        client = client.from_session(caller);
    }
    if outstanding >= MAX_WAITING && op.waits_for_completion() {
        return Err(busy());
    }
    client.call(op).await.map_err(failure)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Subscribe {
    session: Option<String>,
    events: bool,
    updates: bool,
    /// Only the updates after this one.
    since: Option<Cursor>,
    /// Send the entries before this one first.
    before: Option<u64>,
    /// Send the entries after this one first.
    after: Option<u64>,
    /// Send the entries around this place first.
    at: Option<Place>,
    /// Send the transcript of this agent too.
    agent: Option<Watched>,
    /// The controller is a UI in front of a user.
    viewer: Option<Viewer>,
}

enum Subscription {
    Inventory(Watch),
    Events(EventStream),
    Updates(Box<Follow>),
}

impl Subscription {
    async fn open(host: &Host, mut params: Value) -> Result<Self, rpc::RpcError> {
        let host = target(host, &mut params)?;
        let caller = text(&mut params, "caller")?;
        let params: Subscribe = optional(params)?;
        let Some(session) = params.session else {
            if params.events || params.updates {
                return Err(rpc::RpcError::invalid_params("expected a session ID"));
            }
            return Ok(Self::Inventory(host.watch()));
        };
        let mut client = host.session(&session);
        if let Some(caller) = caller {
            client = client.from_session(caller);
        }
        if params.updates {
            let at = Following {
                since: params.since,
                wanted: wanted(params.before.map(Earlier::before), params.after, params.at),
                agent: params.agent,
            };
            let follow = Follow::open(client, at, params.viewer);
            return Ok(Self::Updates(Box::new(follow.await.map_err(failure)?)));
        }
        if params.events {
            return Ok(Self::Events(client.events().await.map_err(failure)?));
        }
        known(&client).await.map_err(failure)?;
        Ok(Self::Inventory(client.watch()))
    }

    /// The next notification, and whether it is the last.
    async fn next(&mut self) -> (&'static str, Value, bool) {
        let closed = |error: Option<String>| ("sessions/closed", json!({"error": error}), true);
        match self {
            Self::Inventory(watch) => match watch.changed().await {
                Ok(inventory) => ("sessions/changed", json!(inventory), false),
                Err(error) => closed(Some(error.to_string())),
            },
            Self::Updates(follow) => loop {
                return match follow.next().await {
                    Ok(Some(Followed::Update(update))) => {
                        ("sessions/update", json!({ "update": update }), false)
                    }
                    Ok(Some(Followed::Moved(moved))) => (
                        "sessions/update",
                        json!({ "update": Update { moved: Some(moved), ..Update::default() } }),
                        false,
                    ),
                    Ok(Some(Followed::Ended(ended))) => (
                        "sessions/update",
                        json!({ "update": Update { ended: Some(ended), ..Update::default() } }),
                        false,
                    ),
                    // Whoever asked passes the answer on.
                    Ok(Some(Followed::Answered(_))) => continue,
                    // It looks for the session by itself.
                    Ok(Some(Followed::Lost)) => continue,
                    Ok(None) => closed(None),
                    Err(error) => closed(Some(error.to_string())),
                };
            },
            Self::Events(stream) => match stream.next().await {
                Ok(Some(event)) => ("sessions/event", json!(event), false),
                result => closed(result.err()),
            },
        }
    }
}

/// Fails unless the session runs.
async fn known(client: &Client) -> Result<(), SessionError> {
    let inventory = client.host().list().await?;
    let status = inventory.session(client.session())?;
    status.map(drop).ok_or(ControlError::UnknownSession.into())
}

async fn write_response(
    writer: &mut FrameWriter<impl tokio::io::AsyncWrite + Unpin>,
    message: &Value,
) -> Result<(), String> {
    writer.write_or_else(message, || too_large(message)).await
}

/// The answer in place of `message`, which exceeds the frame limit.
fn too_large(message: &Value) -> Value {
    let error = failure(ControlError::ResponseTooLarge.into());
    rpc::response(&message["id"], Err(error))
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
    /// It is a subscription. One that shows a session takes what its user does.
    subscription: Option<Arc<OnceLock<FollowHandle>>>,
}

/// What a controller can say over a subscription.
const SAID: [&str; 6] = ["act", "earlier", "later", "at", "watch", "start_over"];

/// Does what a controller says over a subscription, or returns `None` for
/// everything else. It is said when this returns, which keeps the order.
fn say(
    running: &HashMap<String, Running>,
    method: &str,
    params: &Value,
) -> Option<Result<Option<Doing>, rpc::RpcError>> {
    let name = method.strip_prefix("sessions/")?;
    let subscription = params.get("subscription")?.to_string();
    let mut params = params.clone();
    params["say"] = name.into();
    let say = match Say::deserialize(params) {
        Ok(say) => say,
        Err(_) if !SAID.contains(&name) => return None,
        Err(error) => return Some(Err(rpc::RpcError::invalid_params(error.to_string()))),
    };
    let request = running.get(&subscription);
    let Some(handle) = request.and_then(|request| request.subscription.as_ref()?.get()) else {
        let error = "no such subscription shows a session";
        return Some(Err(rpc::RpcError::invalid_params(error)));
    };
    match say {
        Say::Act { action, key, .. } => return Some(Ok(Some(handle.ask(action, key)))),
        // It cancels the request instead.
        Say::Forget { .. } => return None,
        Say::Earlier(earlier) => handle.fetch(Wanted::Before(earlier)),
        Say::Later { after } => handle.fetch(Wanted::After { after }),
        Say::At { at } => handle.fetch(Wanted::At { at }),
        Say::Watch { agent } => handle.watch_agent(agent),
        Say::StartOver => handle.start_over(),
    }
    Some(Ok(None))
}

/// Answers requests from one controller about the sessions of `host`. They run side by side, and a
/// subscription is a request that keeps notifying until it is cancelled.
pub async fn serve(
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
    host: Host,
) -> Result<(), String> {
    serve_only(input, output, host, Grant::Everything).await
}

/// Answers what `grant` allows, and refuses everything else.
pub(crate) async fn serve_only(
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
    host: Host,
    grant: Grant,
) -> Result<(), String> {
    let mut reader = FrameReader::new("controller", BufReader::new(input));
    let mut writer = FrameWriter::new("controller", output);
    let (messages, mut outgoing) = mpsc::channel(16);
    let mut queue = Queue::default();
    let mut tasks = tokio::task::JoinSet::new();
    let mut running = HashMap::<String, Running>::new();
    let mut sequence = 0;
    loop {
        let frame = tokio::select! {
            Some(message) = outgoing.recv() => {
                queue.push(message, too_large)?;
                continue;
            }
            _ = std::future::ready(()), if queue.ready() => {
                queue.write(&mut writer).await?;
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
                for request in running.values().filter(|r| r.subscription.is_some()) {
                    request.cancel.cancel();
                }
                queue.stop_confirming();
                return tokio::time::timeout(Duration::from_secs(6), async {
                    loop {
                        while queue.ready() {
                            queue.write(&mut writer).await?;
                        }
                        let Some(message) = outgoing.recv().await else {
                            return Ok(());
                        };
                        queue.push(message, too_large)?;
                    }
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
                    if method == "initialize" && params[JOINS] == true {
                        queue.join();
                    }
                    if let Err(error) = grant.check(&method, &params) {
                        rpc::response(&id, Err(error))
                    } else if method == "sessions/unsubscribe" {
                        let ended = running.remove(&params["subscription"].to_string());
                        if let Some(request) = &ended {
                            request.cancel.cancel();
                        }
                        rpc::response(&id, Ok(json!({"unsubscribed": ended.is_some()})))
                    } else if outstanding >= 64 {
                        rpc::response(&id, Err(busy()))
                    } else {
                        sequence += 1;
                        let key = id.to_string();
                        let said = say(&running, &method, &params);
                        let subscription = (method == "sessions/subscribe").then(Arc::default);
                        let cancel = CancellationToken::new();
                        let request = Running {
                            sequence,
                            cancel: cancel.clone(),
                            subscription: subscription.clone(),
                        };
                        let (messages, done) = (messages.clone(), (key.clone(), sequence));
                        let host = host.clone();
                        tasks.spawn(async move {
                            let out = Outbox {
                                messages,
                                cancel: cancel.clone(),
                            };
                            let work = async {
                                if let Some(handle) = subscription {
                                    let open = (id, params, outstanding);
                                    return subscribe(&host, open, &handle, &out).await;
                                }
                                let result = match said {
                                    Some(Ok(Some(mut doing))) => loop {
                                        match doing.next().await {
                                            Answered::Part(part) => {
                                                let part = json!({"request": id, "part": part});
                                                out.send(rpc::notification(PART, part)).await;
                                            }
                                            Answered::Done(reply) => break reply.map_err(failure),
                                        }
                                    },
                                    Some(Ok(None)) => Ok(json!({})),
                                    Some(Err(error)) => Err(error),
                                    None => call(&host, grant, &method, params, outstanding).await,
                                };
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
                Some(rpc::Incoming::Notification { method, params }) if method == CONFIRM => {
                    queue.confirm(params["bytes"].as_u64().unwrap_or(0));
                    continue;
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
async fn subscribe(
    host: &Host,
    (id, params, outstanding): (Value, Value, usize),
    handle: &OnceLock<FollowHandle>,
    out: &Outbox,
) {
    let opened = if outstanding >= MAX_WAITING {
        Err(busy())
    } else {
        Subscription::open(host, params).await
    };
    let (mut subscription, answer) = match opened {
        Ok(subscription) => (Some(subscription), Ok(json!({"subscription": id}))),
        Err(error) => (None, Err(error)),
    };
    if let Some(Subscription::Updates(follow)) = &subscription {
        let _ = handle.set(follow.handle());
    }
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
