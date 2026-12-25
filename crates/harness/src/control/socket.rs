//! One request per connection, except that a follower keeps talking. Neither a
//! slow reader nor a stalled owner may accumulate unbounded tasks or hold up the
//! session loop.
use super::{transport, Call, Envelope, Operation, Reply, Response};
use crate::session_host::feed::{LastAction, Next};
use futures_util::stream::{FuturesUnordered, StreamExt};
use protocol::feed::{Cursor, Earlier, Update};
use smelt_control::wire::{Answer, Part, Say};
use smelt_control::{Action, ControlError, SessionError};
use smelt_core::lua::ApiCaller;
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{sleep_until, timeout, Instant};
use tokio_util::sync::CancellationToken;

const MAX_CONNECTIONS: usize = 16;
/// Leaves connections available for cancellation and approval.
const MAX_WAITS: usize = 12;

pub(super) struct Listener {
    path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    pub fn bind(tx: mpsc::Sender<Call>, control: watch::Receiver<bool>) -> std::io::Result<Self> {
        let (path, acceptor) = transport::bind()?;
        let task = tokio::spawn(async move {
            let mut jobs = JoinSet::new();
            let waits = Arc::new(Semaphore::new(MAX_WAITS));
            loop {
                tokio::select! {
                    Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                    accepted = acceptor.accept(), if jobs.len() < MAX_CONNECTIONS => {
                        let Ok(stream) = accepted else { break };
                        jobs.spawn(serve(stream, tx.clone(), waits.clone(), control.clone()));
                    }
                }
            }
        });
        Ok(Self { path, task })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Answers the request on `stream`.
async fn serve(
    stream: impl AsyncRead + AsyncWrite,
    tx: mpsc::Sender<Call>,
    waits: Arc<Semaphore>,
    mut control: watch::Receiver<bool>,
) -> Result<(), String> {
    let (input, output) = tokio::io::split(stream);
    let mut reader = FrameReader::new("controller", BufReader::new(input));
    let Some(Frame::Json(frame)) = timeout(Duration::from_secs(5), reader.read())
        .await
        .map_err(|_| "controller timeout")??
    else {
        return Ok(());
    };
    let mut writer = FrameWriter::agent("controller", output);
    // Another version of smelt may know requests this one does not.
    let Ok(envelope) = serde_json::from_value::<Envelope>(frame) else {
        let error: Reply = Err(ControlError::Unsupported.into());
        writer.write(&serde_json::json!(error)).await?;
        return Ok(());
    };
    let operation = &envelope.operation;
    let slot = if operation.waits_for_completion() || operation.streams() {
        let Ok(permit) = waits.try_acquire_owned() else {
            let error: Reply = Err("too many waiting requests".into());
            writer.write(&serde_json::json!(error)).await?;
            return Ok(());
        };
        Some(Arc::new(permit))
    } else {
        None
    };
    let last_action = LastAction::default();
    let follower = match operation {
        Operation::Follow { viewer, .. } => Some(Follower {
            session: envelope.session.clone(),
            from: envelope.from.clone(),
            shows: viewer.is_some(),
            last_action: last_action.clone(),
            owner: tx.clone(),
        }),
        _ => None,
    };
    let needs_control = super::needs_control(operation);
    let revoked = async move {
        if !needs_control || control.wait_for(|given| *given).await.is_err() {
            std::future::pending::<()>().await;
        }
        let _ = control.wait_for(|given| !given).await;
    };
    let (reply, rx) = oneshot::channel();
    let (ack, flushed) = matches!(
        envelope.operation,
        super::Operation::Stop { .. } | super::Operation::Restart
    )
    .then(oneshot::channel)
    .unzip();
    tx.send(Call {
        envelope,
        slot: slot.clone(),
        reply,
        flushed,
        shows: false,
        last_action,
        parts: None,
    })
    .await
    .map_err(|_| "session closed")?;
    let respond = async {
        let result: Reply = match rx
            .await
            .map_err(|_| "request withdrawn or session closed")?
        {
            Ok(Response::Events(mut events)) => {
                let ack: Reply = Ok(serde_json::Value::Null);
                writer.write(&serde_json::json!(ack)).await?;
                while let Some(event) = events.next().await {
                    writer.write(&serde_json::json!(event)).await?;
                }
                return Ok(None);
            }
            Ok(Response::Follow(update, connection)) => {
                let ack: Reply = Ok(serde_json::Value::Null);
                writer.write(&serde_json::json!(ack)).await?;
                return Ok(Some((update, connection)));
            }
            Ok(response) => response.reply().wait().await,
            Err(error) => Err(error),
        };
        writer
            .write_or_else(&serde_json::json!(result), || {
                let error: Reply = Err(ControlError::ResponseTooLarge.into());
                serde_json::json!(error)
            })
            .await?;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        Ok::<_, String>(None)
    };
    let followed = tokio::select! {
        biased;
        result = respond => result?,
        _ = reader.read() => None,
        () = revoked => None,
    };
    if let (Some((update, _connection)), Some(follower)) = (followed, follower) {
        follower.stream(update, &mut reader, &mut writer).await?;
    }
    Ok(())
}

/// The most often a follower gets an update. Changes within one interval
/// arrive together.
const UPDATE_INTERVAL: Duration = Duration::from_millis(16);

/// How long to wait before entries that could not be read are read again. The
/// pause doubles each time, up to the limit.
const READ_AGAIN: Duration = Duration::from_millis(100);
const READ_AGAIN_LIMIT: Duration = Duration::from_secs(5);

/// How many requests of one follower may wait for their answers.
const MAX_ASKED: usize = 64;

/// A connection that follows the session. The follower may also say what its
/// user does, which the session does in order.
struct Follower {
    session: String,
    from: Option<String>,
    /// It is a UI, which goes along when the session starts over.
    shows: bool,
    /// Of this connection.
    last_action: LastAction,
    owner: mpsc::Sender<Call>,
}

/// Entries that a follower asked for and did not get yet.
struct Wanted {
    earlier: Earlier,
    /// How long to wait after the next time they can't be read.
    pause: Duration,
    /// When to read them again. `None` while they are being read.
    again: Option<Instant>,
}

type Asked = Pin<Box<dyn Future<Output = Answer> + Send>>;

impl Follower {
    async fn stream(
        mut self,
        first: oneshot::Receiver<Next>,
        reader: &mut FrameReader<impl AsyncBufRead + Unpin>,
        writer: &mut FrameWriter<impl AsyncWrite + Unpin>,
    ) -> Result<(), String> {
        let mut since = None;
        let mut wanted: Option<Wanted> = None;
        let mut asked = FuturesUnordered::<Asked>::new();
        // Stop the calls that run. They go on when the connection ends.
        let mut stops = HashMap::<u64, CancellationToken>::new();
        let (part, mut parts) = mpsc::unbounded_channel::<Part>();
        let mut update: UpdateSoon = Box::pin(async { Ok(ready(first).await?) });
        loop {
            let again = wanted.as_ref().and_then(|wanted| wanted.again);
            tokio::select! {
                biased;
                // What a call gave comes before its answer.
                Some(part) = parts.recv() => writer.write(&serde_json::json!(part)).await?,
                // The answer to what made the session move comes before word
                // that it did.
                Some(answer) = asked.next(), if !asked.is_empty() => {
                    stops.remove(&answer.answer);
                    let too_large = || Answer {
                        answer: answer.answer,
                        reply: Err(ControlError::ResponseTooLarge.into()),
                    };
                    let message = serde_json::json!(answer);
                    writer.write_or_else(&message, || serde_json::json!(too_large())).await?;
                }
                frame = reader.read() => {
                    let Ok(Some(Frame::Json(frame))) = frame else {
                        return Ok(());
                    };
                    match serde_json::from_value(frame) {
                        Ok(Say::Act { id, session, action, key }) => {
                            let full = asked.len() >= MAX_ASKED;
                            let caller = matches!(action, Action::Call { .. }).then(|| {
                                let (part, cancel) = (part.clone(), CancellationToken::new());
                                stops.insert(id, cancel.clone());
                                ApiCaller {
                                    parts: Box::new(move |given| {
                                        let _ = part.send(Part { part_of: id, part: given });
                                    }),
                                    cancel,
                                }
                            });
                            let act = Operation::Act { action, key };
                            let reply = match full {
                                true => Err("too many waiting requests".into()),
                                false => Ok(self.call(session, act, caller).await?),
                            };
                            asked.push(Box::pin(answer(id, reply)));
                        }
                        Ok(Say::Forget { id }) => {
                            if let Some(stop) = stops.remove(&id) {
                                stop.cancel();
                            }
                        }
                        Ok(Say::Earlier(earlier)) => {
                            wanted = Some(Wanted {
                                earlier,
                                pause: READ_AGAIN,
                                again: None,
                            });
                            update = self.update(since.clone(), Some(earlier), Duration::ZERO);
                        }
                        Ok(Say::StartOver) => {
                            wanted = None;
                            update = self.update(None, None, Duration::ZERO);
                        }
                        // Another version of smelt may say more.
                        Err(_) => {}
                    }
                }
                () = sleep_until(again.unwrap_or_else(Instant::now)), if again.is_some() => {
                    let earlier = wanted.as_mut().map(|wanted| {
                        wanted.again = None;
                        wanted.earlier
                    });
                    update = self.update(since.clone(), earlier, Duration::ZERO);
                }
                sent = &mut update => {
                    let sent = sent?;
                    writer.write(&serde_json::json!(sent)).await?;
                    if sent.ended.is_some() {
                        return Ok(());
                    }
                    since = Some(sent.cursor);
                    if sent.reset || sent.earlier.is_some() {
                        wanted = None;
                    }
                    if let Some(wanted) = wanted.as_mut().filter(|wanted| wanted.again.is_none()) {
                        wanted.again = Some(Instant::now() + wanted.pause);
                        wanted.pause = (wanted.pause * 2).min(READ_AGAIN_LIMIT);
                    }
                    if let Some(moved) = sent.moved {
                        if !self.shows || moved.elsewhere {
                            return Ok(());
                        }
                        self.session = moved.session;
                        since = None;
                        wanted = None;
                    }
                    // Asking for the next one only once the last is written is
                    // what keeps a slow reader from piling up work.
                    update = self.update(since.clone(), None, UPDATE_INTERVAL);
                }
            }
        }
    }

    /// What comes after `since`, once there is something. Dropping it before
    /// loses nothing.
    fn update(
        &self,
        since: Option<Cursor>,
        earlier: Option<Earlier>,
        pause: Duration,
    ) -> UpdateSoon {
        let next = Operation::Follow {
            since,
            before: earlier.map(|earlier| earlier.before),
            through: earlier.and_then(|earlier| earlier.through),
            viewer: None,
        };
        let (call, response) = self.request(self.session.clone(), next, None);
        let owner = self.owner.clone();
        Box::pin(async move {
            tokio::time::sleep(pause).await;
            owner.send(call).await.map_err(|_| "session closed")?;
            match response.await.map_err(|_| "session closed")? {
                Ok(Response::Follow(update, _)) => Ok(ready(update).await?),
                _ => Err("the session can no longer be followed".into()),
            }
        })
    }

    fn request(
        &self,
        session: String,
        operation: Operation,
        parts: Option<ApiCaller>,
    ) -> (Call, Asking) {
        let (reply, response) = oneshot::channel();
        let call = Call {
            envelope: Envelope {
                session,
                operation,
                from: self.from.clone(),
            },
            slot: None,
            reply,
            flushed: None,
            shows: self.shows,
            last_action: self.last_action.clone(),
            parts,
        };
        (call, response)
    }

    async fn call(
        &self,
        session: String,
        operation: Operation,
        parts: Option<ApiCaller>,
    ) -> Result<Asking, String> {
        let (call, response) = self.request(session, operation, parts);
        self.owner.send(call).await.map_err(|_| "session closed")?;
        Ok(response)
    }
}

type Asking = oneshot::Receiver<Result<Response, SessionError>>;
type UpdateSoon = Pin<Box<dyn Future<Output = Result<Update, String>> + Send>>;

async fn ready(update: oneshot::Receiver<Next>) -> Result<Update, &'static str> {
    let next = update.await.map_err(|_| "conversation closed")?;
    Ok(next.finish().await)
}

async fn answer(id: u64, response: Result<Asking, SessionError>) -> Answer {
    let reply = async {
        let response = response?.await.map_err(|_| ControlError::Disconnected)??;
        response.reply().wait().await
    };
    Answer {
        answer: id,
        reply: reply.await,
    }
}

#[tokio::test]
async fn oversized_wait_returns_a_control_error_instead_of_disconnecting() {
    use smelt_control::TurnAnswer;
    use smelt_core::host::TurnReply;
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let (tx, mut calls) = mpsc::channel(1);
    let (_control, given) = watch::channel(true);
    let task = tokio::spawn(serve(server, tx, Arc::new(Semaphore::new(1)), given));
    FrameWriter::new("test", &mut client)
        .write(&serde_json::json!({
            "session":"owner", "operation":{"method":"wait", "submission":"one"}
        }))
        .await
        .unwrap();
    let call = calls.recv().await.unwrap();
    let (reply, receipt) = TurnReply::channel();
    assert!(call.reply.send(Ok(Response::Turn(receipt))).is_ok());
    reply.finish(Ok(TurnAnswer {
        turn: 1,
        text: Some("\0".repeat(3 * 1024 * 1024)),
        text_omitted: false,
    }));
    let mut reader = FrameReader::new("test", BufReader::new(client));
    let Some(Frame::Json(value)) = reader.read().await.unwrap() else {
        panic!("missing error")
    };
    assert!(matches!(
        serde_json::from_value::<Reply>(value).unwrap(),
        Err(SessionError::Control(ControlError::ResponseTooLarge))
    ));
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn entries_that_cannot_be_read_yet_follow_while_updates_go_on() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (tx, mut calls) = mpsc::channel::<Call>(1);
    let (_control, given) = watch::channel(true);
    tokio::spawn(serve(server, tx, Arc::new(Semaphore::new(1)), given));
    let (unreadable, asked) = (4, 7);
    let owner = tokio::spawn(async move {
        let feed = crate::session_host::feed::Feed::default();
        let (mut sent, mut reads) = (0, Vec::new());
        while let Some(call) = calls.recv().await {
            let Operation::Follow { before, .. } = call.envelope.operation else {
                panic!("only follows")
            };
            sent += 1;
            let mut update = Update {
                cursor: Cursor(sent.to_string()),
                reset: sent == 1,
                ..Update::default()
            };
            if let Some(before) = before {
                reads.push(Instant::now());
                if reads.len() > unreadable {
                    update.earlier = Some(Box::new(protocol::feed::Page {
                        before,
                        entries: Vec::new(),
                        prompt: None,
                    }));
                }
            }
            let done = update.earlier.is_some();
            let (reply, next) = oneshot::channel();
            assert!(reply.send(Next::from(update)).is_ok());
            let connection = super::Connection {
                _presence: None,
                _follows: feed.connect(),
            };
            let _ = call.reply.send(Ok(Response::Follow(next, connection)));
            if done {
                return (sent, reads);
            }
        }
        panic!("the page was never read")
    });
    let (read, write) = tokio::io::split(client);
    let mut reader = FrameReader::new("test", BufReader::new(read));
    let mut writer = FrameWriter::new("test", write);
    let follow = serde_json::json!({"session": "owner", "operation": {"method": "follow"}});
    writer.write(&follow).await.unwrap();
    // The acknowledgement and the first update.
    for _ in 0..2 {
        reader.read().await.unwrap();
    }
    let earlier = Say::Earlier(Earlier::before(asked));
    writer.write(&serde_json::json!(earlier)).await.unwrap();
    let page = loop {
        let Some(Frame::Json(update)) = reader.read().await.unwrap() else {
            panic!("missing update")
        };
        let update: Update = serde_json::from_value(update).unwrap();
        if let Some(page) = update.earlier {
            break page;
        }
    };
    assert_eq!(page.before, asked);
    let (sent, reads) = owner.await.unwrap();
    let pauses: Vec<_> = reads.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(pauses[0] >= READ_AGAIN, "{pauses:?}");
    assert!(
        pauses.windows(2).all(|pair| pair[1] > pair[0]),
        "{pauses:?}"
    );
    assert!(
        sent > 10 * reads.len(),
        "{sent} updates, {} reads",
        reads.len()
    );
}
