//! One request per connection, except that a follower keeps talking. Neither a
//! slow reader nor a stalled owner may accumulate unbounded tasks or hold up the
//! session loop.
use super::{Call, Caller, Envelope, Operation, Reply, Response};
use crate::session::feed::{LastAction, Next};
use futures_util::stream::{FuturesUnordered, StreamExt};
use protocol::feed::Update;
use smelt_control::wire::{Answer, Following, Part, Say, Watched};
use smelt_control::{transport, Action, ControlError, SessionError};
use smelt_core::lua::ApiCaller;
use smelt_jsonrpc::ndjson::{Frame, FrameReader, FrameWriter};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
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
    _address: transport::Address,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    pub fn bind(tx: mpsc::Sender<Call>, control: watch::Receiver<bool>) -> std::io::Result<Self> {
        let (address, mut acceptor) = transport::bind()?;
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
        Ok(Self {
            _address: address,
            task,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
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
    let Ok(Envelope {
        session,
        operation,
        from,
    }) = serde_json::from_value(frame)
    else {
        let error: Reply = Err(ControlError::Unsupported.into());
        writer.write(&serde_json::json!(error)).await?;
        return Ok(());
    };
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
    let (follows, shows) = match &operation {
        Operation::Follow { agent, viewer, .. } => (Some(agent.clone()), viewer.is_some()),
        _ => (None, false),
    };
    let speaker = Speaker {
        session,
        from,
        shows,
        last_action: LastAction::default(),
    };
    let needs_control = super::needs_control(&operation);
    let revoked = async move {
        if !needs_control || control.wait_for(|given| *given).await.is_err() {
            std::future::pending::<()>().await;
        }
        let _ = control.wait_for(|given| !given).await;
    };
    let (ack, flushed) = matches!(operation, Operation::Stop { .. } | Operation::Restart)
        .then(oneshot::channel)
        .unzip();
    let (mut call, rx) = speaker.call(operation, None);
    // Both keep the slot: the work can outlive the connection.
    call.caller.slot = slot.clone();
    call.flushed = flushed;
    tx.send(call).await.map_err(|_| "session closed")?;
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
    if let (Some((update, _connection)), Some(agent)) = (followed, follows) {
        let follower = Follower {
            speaker,
            owner: tx,
            agent,
        };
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
    speaker: Speaker,
    owner: mpsc::Sender<Call>,
    /// The agent that it watches from the start.
    agent: Option<Watched>,
}

/// When to ask again for entries that could not be read.
struct ReadAgain {
    /// `None` while they are being read, or nobody wants any.
    at: Option<Instant>,
    /// How long to wait after the next time.
    pause: Duration,
}

impl Default for ReadAgain {
    fn default() -> Self {
        Self {
            at: None,
            pause: READ_AGAIN,
        }
    }
}

impl ReadAgain {
    /// An update came, after which the follower still `wants` entries or not.
    fn updated(&mut self, wants: bool) {
        if !wants {
            *self = Self::default();
        } else if self.at.is_none() {
            self.at = Some(Instant::now() + self.pause);
            self.pause = (self.pause * 2).min(READ_AGAIN_LIMIT);
        }
    }

    /// What a follower that is `at` asks for meanwhile.
    fn next(&self, at: &Following) -> Following {
        let mut next = at.clone();
        next.wanted = next.wanted.filter(|_| self.at.is_none());
        next
    }
}

pub(super) type Asked = Pin<Box<dyn Future<Output = Answer> + Send>>;

impl Follower {
    async fn stream(
        self,
        first: oneshot::Receiver<Next>,
        reader: &mut FrameReader<impl AsyncBufRead + Unpin>,
        writer: &mut FrameWriter<impl AsyncWrite + Unpin>,
    ) -> Result<(), String> {
        let mut at = Following {
            agent: self.agent.clone(),
            ..Following::default()
        };
        let mut again = ReadAgain::default();
        let mut asked = FuturesUnordered::<Asked>::new();
        // Stop the calls that run. They go on when the connection ends.
        let mut stops = HashMap::<u64, CancellationToken>::new();
        let (part, mut parts) = mpsc::unbounded_channel::<Part>();
        // An answer waits for an update from after it was given, so that the
        // follower sees what a request did before it hears that it is done.
        // The next update is recent enough for the first `shown` of them.
        let mut answers = VecDeque::<Answer>::new();
        let mut shown = 0;
        let mut update: UpdateSoon = Box::pin(async { Ok(ready(first).await?) });
        loop {
            let read_again = again.at;
            tokio::select! {
                biased;
                // What a call gave comes before its answer.
                Some(part) = parts.recv() => writer.write(&serde_json::json!(part)).await?,
                Some(answer) = asked.next(), if !asked.is_empty() => {
                    stops.remove(&answer.answer);
                    answers.push_back(answer);
                    if shown == 0 {
                        shown = answers.len();
                        update = self.update_now(again.next(&at));
                    }
                }
                frame = reader.read() => {
                    let Ok(Some(Frame::Json(frame))) = frame else {
                        return Ok(());
                    };
                    match serde_json::from_value(frame) {
                        Ok(Say::Act { id, action, key, .. }) => {
                            let full = asked.len() >= MAX_ASKED;
                            let reply = match full {
                                true => Err("too many waiting requests".into()),
                                false => {
                                    let (caller, stop) = caller(id, &action, &part).unzip();
                                    stops.extend(stop.map(|stop| (id, stop)));
                                    let act = Operation::Act { action, key };
                                    let (call, response) = self.speaker.call(act, caller);
                                    self.owner.send(call).await.map_err(|_| "session closed")?;
                                    Ok(response)
                                }
                            };
                            asked.push(Box::pin(answer(id, reply)));
                        }
                        Ok(Say::Forget { id }) => {
                            if let Some(stop) = stops.remove(&id) {
                                stop.cancel();
                            }
                        }
                        Ok(say) => {
                            at.say(&say);
                            if say.wanted().is_some() {
                                again = ReadAgain::default();
                            }
                            shown = answers.len();
                            update = self.update_now(again.next(&at));
                        }
                        // Another version of smelt may say more.
                        Err(_) => {}
                    }
                }
                () = sleep_until(read_again.unwrap_or_else(Instant::now)), if read_again.is_some() => {
                    again.at = None;
                    shown = answers.len();
                    update = self.update_now(again.next(&at));
                }
                sent = &mut update => {
                    // Nothing comes after word that the session ended.
                    let last = match &sent {
                        Ok(sent) => sent.ended.is_some() || sent.moved.is_some(),
                        Err(_) => true,
                    };
                    if last {
                        write_answers(writer, answers.drain(..)).await?;
                    }
                    let sent = sent?;
                    writer.write(&serde_json::json!(sent)).await?;
                    if last {
                        return Ok(());
                    }
                    write_answers(writer, answers.drain(..shown)).await?;
                    at.take(&sent);
                    again.updated(at.wanted.is_some());
                    // Asking for the next one only once the last is written is
                    // what keeps a slow reader from piling up work.
                    shown = answers.len();
                    update = match shown {
                        0 => self.update_soon(again.next(&at)),
                        _ => self.update_now(again.next(&at)),
                    };
                }
            }
        }
    }

    /// How the session is now for a follower that is `at`. Dropping it before
    /// loses nothing.
    fn update_now(&self, at: Following) -> UpdateSoon {
        self.update(at, Duration::ZERO, true)
    }

    /// What comes next, once there is something.
    fn update_soon(&self, at: Following) -> UpdateSoon {
        self.update(at, UPDATE_INTERVAL, false)
    }

    fn update(&self, at: Following, pause: Duration, at_once: bool) -> UpdateSoon {
        let (mut call, response) = self.speaker.call(at.next(None), None);
        call.caller.at_once = at_once;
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
}

async fn write_answers(
    writer: &mut FrameWriter<impl AsyncWrite + Unpin>,
    answers: impl Iterator<Item = Answer>,
) -> Result<(), String> {
    for answer in answers {
        let too_large = || Answer {
            answer: answer.answer,
            reply: Err(ControlError::ResponseTooLarge.into()),
        };
        let message = serde_json::json!(answer);
        writer
            .write_or_else(&message, || serde_json::json!(too_large()))
            .await?;
    }
    Ok(())
}

/// Who hears what the function that request `id` calls gives, and what stops it.
pub(super) fn caller(
    id: u64,
    action: &Action,
    parts: &mpsc::UnboundedSender<Part>,
) -> Option<(ApiCaller, CancellationToken)> {
    if !matches!(action, Action::Call { .. }) {
        return None;
    }
    let (parts, cancel) = (parts.clone(), CancellationToken::new());
    let caller = ApiCaller {
        parts: Box::new(move |part| {
            let _ = parts.send(Part { part_of: id, part });
        }),
        cancel: cancel.clone(),
    };
    Some((caller, cancel))
}

/// Who says something on a connection.
#[derive(Clone, Default)]
pub(super) struct Speaker {
    pub session: String,
    pub from: Option<String>,
    /// It is a UI.
    pub shows: bool,
    /// Of this connection.
    pub last_action: LastAction,
}

impl Speaker {
    pub fn call(&self, operation: Operation, parts: Option<ApiCaller>) -> (Call, Asking) {
        let (reply, response) = oneshot::channel();
        let call = Call {
            session: self.session.clone(),
            operation,
            caller: Caller {
                shows: self.shows,
                last_action: self.last_action.clone(),
                parts,
                controls: true,
                ..Caller::trusted(self.from.clone())
            },
            reply,
            flushed: None,
        };
        (call, response)
    }
}

pub(super) type Asking = oneshot::Receiver<Result<Response, SessionError>>;
type UpdateSoon = Pin<Box<dyn Future<Output = Result<Update, String>> + Send>>;

async fn ready(update: oneshot::Receiver<Next>) -> Result<Update, &'static str> {
    let next = update.await.map_err(|_| "conversation closed")?;
    Ok(next.finish().await)
}

/// What the session answers to the request `id`. A session that ends leaves some
/// without an answer, and their connection with it.
pub(super) async fn answer(id: u64, response: Result<Asking, SessionError>) -> Answer {
    let reply = async {
        let Ok(response) = response?.await else {
            return std::future::pending().await;
        };
        response?.reply().wait().await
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
    use protocol::feed::{Cursor, Page, Wanted};
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (tx, mut calls) = mpsc::channel::<Call>(1);
    let (_control, given) = watch::channel(true);
    tokio::spawn(serve(server, tx, Arc::new(Semaphore::new(1)), given));
    let (unreadable, asked) = (4, 7);
    let owner = tokio::spawn(async move {
        let feed = crate::session::feed::Feed::default();
        let (mut sent, mut reads) = (0, Vec::new());
        while let Some(call) = calls.recv().await {
            let Operation::Follow { before, .. } = call.operation else {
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
                    update.page = Some(Box::new(Page {
                        wanted: Wanted::before(before),
                        entries: Vec::new(),
                        first: None,
                        end: false,
                        prompt: None,
                    }));
                }
            }
            let done = update.page.is_some();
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
    let earlier = Say::from(Wanted::before(asked));
    writer.write(&serde_json::json!(earlier)).await.unwrap();
    let page = loop {
        let Some(Frame::Json(update)) = reader.read().await.unwrap() else {
            panic!("missing update")
        };
        let update: Update = serde_json::from_value(update).unwrap();
        if let Some(page) = update.page {
            break page;
        }
    };
    assert_eq!(page.wanted, Wanted::before(asked));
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
