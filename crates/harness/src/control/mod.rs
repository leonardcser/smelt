//! What other processes ask of the session. A bounded mailbox brings it to the
//! main loop, also while the session waits for a permission decision.

use crate::session::{
    actions::{Done, SETTLED},
    changes::Review,
    control::ExitIntent,
    feed::{Acts, Follower, Next},
    inspect::{self, Providers},
    observe::Observer,
    queue::Literal,
    sender::Asker,
    submissions::{self, Submitted},
    viewers::Presence,
    Session,
};
use smelt_control::wire::{Envelope, Operation, Reply};
use smelt_control::{approval, Action, Decision, EndedHow, Request, SubmissionId, Usage};
#[cfg(feature = "harness")]
pub mod link;
mod socket;

use crate::transcript::SessionTranscript;
use protocol::ask::{Approval, Ask, ConfirmChoice};
use protocol::feed::Find;
use protocol::{DeliveryEvent, HistoryNote};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use smelt_control::public_status::LiveControl;
use smelt_core::confirms::ConfirmEntry;
use smelt_core::host::{ControlError, PendingReply, SessionError, TurnReceipt, TurnReply};
use smelt_core::lua::{ApiCaller, Parts};
use smelt_core::part::Part as _;
use smelt_core::{RequestId, SessionCore};
use smelt_session::conversation::{self, Query};
use smelt_session::turns::Submission;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;

const MAX_MESSAGE_BYTES: usize = 4096;
const MESSAGES_PER_MINUTE: usize = 8;

/// Counts one long request until its connection and the work it started end.
type WaitSlot = Arc<OwnedSemaphorePermit>;

/// An operation that somebody asks of the session through its endpoint.
pub struct Call {
    session: String,
    operation: Operation,
    caller: Caller,
    reply: oneshot::Sender<Result<Response, SessionError>>,
    flushed: Option<oneshot::Receiver<()>>,
}

/// Who asks for an operation.
struct Caller {
    /// The session it names itself.
    from: Option<String>,
    slot: Option<WaitSlot>,
    /// It is the connection of a viewer.
    shows: bool,
    /// Of its connection.
    acts: Acts,
    /// If it asks what changes next, it hears of it even if nothing did.
    at_once: bool,
    /// Takes what a function it calls gives before the answer.
    parts: Option<Parts>,
    /// Cancelled once nobody waits for the answer, which stops what is only for
    /// that.
    cancel: CancellationToken,
    /// It is a program at the endpoint, so the user may have to approve what it
    /// changes. Otherwise it is the user or Lua of the session itself, which runs
    /// with the authority of its task.
    controls: bool,
}

impl Caller {
    /// The user, or Lua of the session itself.
    fn trusted(from: Option<String>) -> Self {
        Self {
            from,
            slot: None,
            shows: false,
            acts: Acts::default(),
            at_once: false,
            parts: None,
            cancel: CancellationToken::new(),
            controls: false,
        }
    }
}

/// What an endpoint takes from local processes.
#[derive(Clone, PartialEq, Eq)]
pub enum Access {
    /// Only the UIs of the user.
    Viewers,
    /// Messages from other agents too.
    Messages,
    /// Everything. Whoever holds the key of `approver` answers permission
    /// requests; an empty one leaves them to the user.
    Control { approver: String },
}

/// Listens for as long as its process gives anyone access, whichever
/// conversation is open.
pub struct Endpoint {
    access: Access,
    /// Whether it gives control, for the requests it answers now.
    controlled: watch::Sender<bool>,
    approver_key: Option<[u8; 32]>,
    /// When the latest messages arrived.
    messages: VecDeque<Instant>,
    inbox: mpsc::Receiver<Call>,
    review: Option<Pending>,
    /// Without one, only a [`link`] reaches it.
    _socket: Option<socket::Listener>,
}

/// A session change that waits for an approver.
struct Pending {
    request: String,
    generation: u64,
    review: Review,
}

impl Pending {
    fn description(&self) -> Request {
        Request::Change {
            request: self.request.clone(),
            operation: self.review.description(),
        }
    }
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

impl Endpoint {
    /// Listens, and gives `access`. The UIs that show the session stay
    /// connected. After a failed change the endpoint is closed, so the old
    /// access is not in force.
    pub fn sync(slot: &mut Option<Self>, access: Access) -> Result<(), String> {
        let endpoint = match slot.take() {
            Some(endpoint) if endpoint.access == access => endpoint,
            Some(endpoint) => endpoint.give(access)?,
            None => Self::bind()?.give(access)?,
        };
        endpoint.controlled.send_if_modified(|controlled| {
            let controls = matches!(endpoint.access, Access::Control { .. });
            std::mem::replace(controlled, controls) != controls
        });
        *slot = Some(endpoint);
        Ok(())
    }

    fn bind() -> Result<Self, String> {
        let (tx, inbox) = mpsc::channel(32);
        let (controlled, control) = watch::channel(false);
        let socket = socket::Listener::bind(tx, control).map_err(|e| e.to_string())?;
        Ok(Self::new(inbox, controlled, Some(socket)))
    }

    fn new(
        inbox: mpsc::Receiver<Call>,
        controlled: watch::Sender<bool>,
        socket: Option<socket::Listener>,
    ) -> Self {
        Self {
            access: Access::Viewers,
            controlled,
            approver_key: None,
            messages: VecDeque::new(),
            inbox,
            review: None,
            _socket: socket,
        }
    }

    fn give(mut self, access: Access) -> Result<Self, String> {
        self.approver_key = match &access {
            Access::Control { approver } if !approver.is_empty() => {
                Some(approval::decode(approver)?)
            }
            _ => None,
        };
        self.access = access;
        self.review = None;
        Ok(self)
    }

    pub async fn receive(endpoint: &mut Option<Self>) -> Call {
        if let Some(endpoint) = endpoint {
            if let Some(call) = endpoint.inbox.recv().await {
                return call;
            }
        }
        std::future::pending().await
    }

    pub(crate) fn conversation_changed(&mut self) {
        self.review = None;
    }

    /// A reload changes what a review was checked against.
    fn review(&self, generation: u64) -> Option<&Pending> {
        self.review.as_ref().filter(|p| p.generation == generation)
    }

    pub(crate) fn has_review(&self, generation: u64) -> bool {
        self.review(generation).is_some()
    }

    fn request_review(&mut self, generation: u64, review: Review) -> Result<Request, String> {
        self.approver_key.ok_or("external approvals disabled")?;
        if self.has_review(generation) {
            return Err("an operation is already awaiting approval".into());
        }
        static REVIEWS: AtomicU64 = AtomicU64::new(1);
        let review_id = REVIEWS.fetch_add(1, Ordering::Relaxed);
        let pending = self.review.insert(Pending {
            request: RequestId::Change(review_id).to_string(),
            generation,
            review,
        });
        Ok(pending.description())
    }

    pub fn controls(&self) -> bool {
        matches!(self.access, Access::Control { .. })
    }

    pub(crate) fn takes_messages(&self) -> bool {
        self.access != Access::Viewers
    }

    pub fn status(&self, core: &SessionCore) -> Option<LiveControl> {
        self.controls().then(|| LiveControl {
            approvals: self.approver_key.is_some(),
            requests: {
                let tools = core.confirms.iter();
                let tools = tools.map(|(handle, _)| RequestId::Tool(handle).to_string());
                let review = self.review(core.lua_generation);
                tools.chain(review.map(|it| it.request.clone())).collect()
            },
        })
    }

    /// Limit unsolicited wakes, even if two models keep replying to each other.
    fn admit_message(&mut self, now: Instant) -> Result<(), String> {
        self.messages
            .retain(|at| now.duration_since(*at) < Duration::from_secs(60));
        if self.messages.len() >= MESSAGES_PER_MINUTE {
            return Err("recipient is rate limited; retry in a minute".into());
        }
        self.messages.push_back(now);
        Ok(())
    }
}

/// The call that waits for approval `handle`, as its approver signs it.
fn tool_request(handle: u64, entry: &ConfirmEntry) -> Request {
    Request::Tool {
        request: RequestId::Tool(handle).to_string(),
        tool: entry.req.tool_name.clone(),
        args: entry.req.args.clone(),
        provider: entry.req.provider.clone(),
        access: entry.req.access,
    }
}

/// The change that waits for its approver.
pub(crate) fn review(session: &Session) -> Option<Ask> {
    let generation = session.core.lua_generation;
    let review = session.clients.control.as_ref()?.review(generation)?;
    Some(Ask::Change {
        request: review.request.clone(),
        operation: review.review.description(),
    })
}

impl Call {
    /// Whether the call only asks for what changes next. It changes nothing
    /// that the session shows.
    pub fn follows(&self) -> bool {
        matches!(self.operation, Operation::Follow(_))
    }

    pub async fn serve(self, session: &mut Session) {
        let Self {
            session: id,
            operation,
            caller,
            reply,
            flushed,
        } = self;
        if reply.is_closed() {
            return;
        }
        // The session is saved already. Without an answer, its UI asks the
        // process that runs it next.
        if session.clients.feed.has_ended() && matches!(operation, Operation::Act { .. }) {
            return;
        }
        // Nor would anything do what it is asked for from now on.
        if session.clients.feed.has_ended() && starts_something(&operation) {
            let _ = reply.send(Err(session.gone().into()));
            return;
        }
        let response = admitted(session, &id, &operation, caller.shows)
            .and_then(|()| dispatch(operation, session, caller));
        let accepted = response.is_ok();
        let _ = reply.send(response);
        // Bound the grace period for writing acceptance before listener teardown.
        if let Some(flushed) = flushed.filter(|_| accepted) {
            let _ = tokio::time::timeout(Duration::from_secs(1), flushed).await;
        }
    }
}

/// Whether the session has to do something, now or later, for `operation`.
fn starts_something(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Send { .. }
            | Operation::Message { .. }
            | Operation::Steer { .. }
            | Operation::Ask { .. }
            | Operation::Run { .. }
            | Operation::Change(_)
    )
}

/// Whether `operation` is for controllers alone. A UI shows and does what the
/// session's own terminal does.
fn needs_control(operation: &Operation) -> bool {
    !matches!(
        operation,
        Operation::Follow(_) | Operation::Act { .. } | Operation::Message { .. }
    )
}

/// Whether the endpoint takes `operation` for `session`. With `shows` it comes
/// from a UI in front of it.
fn admitted(
    session: &Session,
    id: &str,
    operation: &Operation,
    shows: bool,
) -> Result<(), SessionError> {
    let endpoint = session.clients.control.as_ref();
    let endpoint = endpoint.ok_or("control disabled")?;
    if session.conversation.id() != id {
        return Err(ControlError::UnknownSession.into());
    }
    if let Operation::Act { action, .. } = operation {
        let leaves = matches!(action, Action::Leave { .. } | Action::Present { .. });
        if shows && session.clients.feed.sends_on() && !leaves {
            return Err("the terminal goes to another session".into());
        }
    }
    let allowed = match operation {
        Operation::Message { .. } => endpoint.takes_messages(),
        operation => !needs_control(operation) || endpoint.controls(),
    };
    allowed
        .then_some(())
        .ok_or_else(|| "the session does not accept control".into())
}

/// Run an operation for Lua of the session itself.
pub(crate) fn call(session: &mut Session, operation: Operation) -> PendingReply {
    let caller = Caller::trusted(Some(session.conversation.id().to_owned()));
    match dispatch(operation, session, caller) {
        Ok(response) => response.reply(),
        Err(error) => PendingReply::Ready(Err(error)),
    }
}

fn checked_text(text: String) -> Result<String, String> {
    if text.trim().is_empty() || text.len() > 65536 {
        return Err("expected 1 to 65536 bytes of nonblank text".into());
    }
    Ok(text)
}

fn message_note(from: String, text: String) -> Result<HistoryNote, String> {
    if from.trim().is_empty() || from.len() > 256 || from.chars().any(char::is_control) {
        return Err("expected a single-line sender of 1 to 256 bytes".into());
    }
    if text.trim().is_empty() || text.len() > MAX_MESSAGE_BYTES {
        return Err(format!(
            "expected 1 to {MAX_MESSAGE_BYTES} bytes of nonblank text"
        ));
    }
    Ok(HistoryNote::delivery(
        DeliveryEvent::AgentMessage { from },
        text,
    ))
}

fn accepted() -> Response {
    Response::Ready(json!(Decision::Accepted { accepted: true }))
}

/// Every change to the session goes through its session, on the session's loop.
fn dispatch(
    operation: Operation,
    session: &mut Session,
    caller: Caller,
) -> Result<Response, SessionError> {
    let Caller {
        from,
        slot,
        shows,
        acts,
        at_once,
        parts,
        cancel,
        controls,
    } = caller;
    let generation = session.core.lua_generation;
    let now = protocol::clock::unix_time_ms(session.core.clock.as_ref());
    let conversation = &session.conversation;
    let ready = |value| Ok(Response::Ready(value));
    match operation {
        Operation::Get => ready(json!(session.snapshot())),
        Operation::Models => ready(json!(inspect::models(&session.core.config))),
        Operation::Providers => ready(json!(Providers::read(session).list())),
        Operation::Modes => ready(json!(session.mode_infos())),
        Operation::Permissions => ready(json!(inspect::permissions(&session.core))),
        Operation::Submissions => ready(json!(conversation.submissions())),
        Operation::Turn { turn } => ready(json!(conversation.turn(turn)?)),
        Operation::Turns { after, limit } => {
            ready(json!(conversation.document().turns().page(after, limit)?))
        }
        Operation::Usage { refresh } => {
            let saved = conversation.session();
            let usage = Usage {
                tokens: saved.session_usage.clone(),
                cost_usd: saved.session_cost_usd,
                accounts: Default::default(),
            };
            Ok(Response::Usage(Providers::read(session), usage, refresh))
        }
        Operation::Events => Ok(Response::Events(session.clients.observations.subscribe())),
        Operation::Follow(follower) => {
            let (at, viewer) = follower.split();
            let clients = &mut session.clients;
            let presence = viewer.map(|viewer| clients.viewers.join(viewer));
            let follower = Follower {
                at,
                shows: shows || presence.is_some(),
                acts,
                at_once,
            };
            let connection = Connection {
                _presence: presence,
                _follows: clients.feed.connect(),
            };
            Ok(Response::Follow(clients.feed.follow(follower), connection))
        }
        Operation::Stop { .. } | Operation::Restart => {
            let intent = match operation {
                Operation::Restart => ExitIntent::Restart,
                Operation::Stop { now: true } => ExitIntent::StopNow,
                _ => ExitIntent::Stop,
            };
            session.check_exit(intent)?;
            let by = session.asked_by(from, controls);
            session.exit_for_control(intent, EndedHow::Stopped { by })?;
            Ok(accepted())
        }
        Operation::Ask { text } => {
            let (tx, rx) = oneshot::channel();
            session.ask_question(
                checked_text(text)?,
                Box::new(move |result| {
                    let _slot = slot;
                    let _ = tx.send(result.map(Value::String));
                }),
            );
            Ok(Response::Callback(rx))
        }
        Operation::Submission { submission } => {
            ready(json!(conversation.submission(&submission)?.state()))
        }
        Operation::Wait { submission } => match conversation.submission(&submission)? {
            Submitted::Live(receipt) => Ok(Response::Turn(receipt)),
            Submitted::Settled(state) => {
                let answer = state.result().ok_or(ControlError::TurnRunning)??;
                ready(json!(answer))
            }
        },
        Operation::Withdraw { submission } => {
            let Submitted::Live(receipt) = conversation.submission(&submission)? else {
                return Err("submission is no longer active".into());
            };
            let by = session.asked_by(from, controls);
            session.withdraw(&receipt, by)?;
            Ok(accepted())
        }
        Operation::Messages {
            view,
            limit,
            before,
        } => {
            let read = Query::page(view, limit, before)?.live(conversation.document())?;
            Ok(Response::Page(read))
        }
        Operation::FindEntry(find) => {
            let found = search(conversation.records(), find, cancel);
            Ok(Response::Later(Box::pin(found)))
        }
        Operation::Last => Ok(Response::Last(Query::last().live(conversation.document())?)),
        Operation::Commands => ready(json!(session.control_commands())),
        Operation::Requests => {
            let endpoint = session.clients.control.as_ref().ok_or("control disabled")?;
            let review = endpoint.review(generation).map(Pending::description);
            let tools = session.core.confirms.iter();
            let tools = tools.map(|(handle, entry)| tool_request(handle, entry));
            ready(json!(tools.chain(review).collect::<Vec<_>>()))
        }
        Operation::Steer { turn, .. } | Operation::Cancel { turn }
            if conversation.turns.running_id() != Some(turn) =>
        {
            Err(ControlError::StaleTurn.into())
        }
        Operation::Cancel { .. } => {
            let by = session.asked_by(from, controls);
            session.cancel_turn(by);
            Ok(accepted())
        }
        Operation::Act { action, key } => {
            // Any other operation answers with something, so it runs again.
            let once = match &action {
                Action::Operation { operation } => matches!(**operation, Operation::Change(_)),
                _ => true,
            };
            let asker = key.clone().map(|key| Asker {
                acts: acts.clone(),
                key,
            });
            let act = |session: &mut Session| match action {
                Action::Operation { operation }
                    if operation.streams() || matches!(*operation, Operation::Act { .. }) =>
                {
                    Err("this operation is a request of its own".into())
                }
                Action::Operation { operation } => {
                    let caller = Caller {
                        slot,
                        cancel,
                        ..Caller::trusted(from)
                    };
                    dispatch(*operation, session, caller)
                }
                action => Ok(
                    match session.act(action, asker, ApiCaller { parts, cancel })? {
                        Done::Now(acted) => Response::Ready(json!(acted)),
                        Done::Later(acted) => {
                            Response::Later(Box::pin(async move { Ok(json!(acted.await?)) }))
                        }
                    },
                ),
            };
            let Some(key) = key else {
                return act(session);
            };
            let response = if !once {
                act(session)?
            } else if let Some(answer) = session.clients.answers.get(&key) {
                Response::Later(Box::pin(answer))
            } else {
                let response = act(session);
                let answer = async { response?.reply().wait().await };
                let answer = session.clients.answers.keep(key.clone(), answer);
                Response::Later(Box::pin(answer))
            };
            session.clients.feed.acted(&acts, key);
            Ok(response)
        }
        _ if session.session_is_read_only() => Err("session is read-only".into()),
        Operation::Change(change) if !controls => {
            session.change(change)?;
            Ok(accepted())
        }
        Operation::Change(change) => {
            let Some(review) = session.change_for_controller(change)? else {
                return Ok(accepted());
            };
            let endpoint = session.clients.control.as_mut();
            let request = endpoint
                .ok_or("control disabled")?
                .request_review(generation, review)?;
            ready(json!(request))
        }
        Operation::Message { from: label, text } => {
            let note = message_note(label, text)?;
            if let Some(endpoint) = &mut session.clients.control {
                endpoint.admit_message(Instant::now())?;
            }
            session.enqueue_delivery(note)?;
            if let Some(sender) = from {
                session
                    .core
                    .peers
                    .received(session.conversation.id(), &sender);
            }
            if controls {
                session.start_next_queued_input_if_idle();
            }
            Ok(accepted())
        }
        Operation::Run { command, args } => {
            if command.len() + args.iter().map(|arg| arg.len() + 1).sum::<usize>() > 65536
                || args.iter().any(|arg| arg.contains('\0'))
            {
                return Err("invalid command arguments (maximum 65536 bytes, no NUL)".into());
            }
            let (tx, rx) = oneshot::channel();
            let reply = Box::new(move |result: Result<(), String>| {
                let _slot = slot;
                let _ = tx.send(result.map(|()| json!(Decision::Accepted { accepted: true })));
            });
            let busy = session.active_run().is_some();
            session.with_lua(|lua| lua.run_control_command(command, args, busy, reply))?;
            Ok(Response::Callback(rx))
        }
        Operation::Send { text, images, key } => {
            let prompt = smelt_control::Prompt {
                text,
                images,
                pasted: false,
            };
            let content = protocol::Content::from(prompt);
            if content.text_content().trim().is_empty() && content.image_count() == 0 {
                return Err("expected nonblank text or an image".into());
            }
            let acknowledge = |submission| {
                Response::Ready(json!(smelt_control::Submission {
                    accepted: true,
                    submission,
                    key: key.clone()
                }))
            };
            let retry = key
                .clone()
                .map(|key| submissions::retry_key(key, &content))
                .transpose()?;
            if let Some(retry) = &retry {
                if let Some(existing) = conversation.repeated(retry)? {
                    return Ok(acknowledge(existing));
                }
            }
            let (reply, receipt) = TurnReply::channel();
            let id = SubmissionId::new(u64::from_be_bytes(random()?));
            // Known before it is queued: an idle session may start it at once.
            let submissions = &mut session.conversation.submissions;
            let submission = Submission {
                id: id.clone(),
                retry,
                from,
            };
            submissions.track(submission, receipt);
            let literal = Literal {
                content,
                sent_at_ms: now,
                reply: Some(reply),
            };
            if let Err(error) = session.submit_literal(literal) {
                session.conversation.submissions.forget(&id);
                return Err(error.into());
            }
            // Lua of this session returns before its loop starts the turn.
            if controls {
                session.start_next_queued_input_if_idle();
            }
            Ok(acknowledge(id))
        }
        Operation::Steer { text, .. } => {
            session.submit_literal(Literal {
                content: protocol::Content::text(checked_text(text)?),
                sent_at_ms: now,
                reply: None,
            })?;
            Ok(accepted())
        }
        Operation::Answer {
            request,
            allow,
            signature,
        } => {
            let id = session.conversation.id().to_owned();
            let endpoint = session.clients.control.as_ref();
            let endpoint = endpoint.ok_or("control disabled")?;
            let key = endpoint.approver_key.ok_or("external approvals disabled")?;
            let verify = |pending| approval::verify(key, &id, &pending, allow, &signature);
            let handle = match RequestId::parse(&request) {
                Some(RequestId::Tool(handle)) => {
                    let entry = session.core.confirms.get(handle).ok_or(SETTLED)?;
                    verify(tool_request(handle, entry))?;
                    handle
                }
                Some(RequestId::Change(_)) => {
                    let review = endpoint.review(generation);
                    let review = review.filter(|review| review.request == request);
                    verify(review.ok_or(SETTLED)?.description())?;
                    let review = session.clients.control.as_mut();
                    let review = review.and_then(|endpoint| endpoint.review.take());
                    if let Some(pending) = review.filter(|_| allow) {
                        session.approve(pending.review)?;
                    }
                    return Ok(accepted());
                }
                Some(RequestId::Question(_)) | None => return Err(SETTLED.into()),
            };
            let choice = if allow {
                ConfirmChoice::Yes
            } else {
                ConfirmChoice::No
            };
            let approval = Approval {
                choice,
                message: None,
            };
            let by = session.asked_by(from, controls);
            session.settle_approval(handle, approval, by)?;
            Ok(accepted())
        }
    }
}

/// What the session knows of a connection that follows it, until it drops this.
struct Connection {
    _presence: Option<Presence>,
    _follows: watch::Receiver<()>,
}

/// Only the connection waits. Dropping it releases the receiver without
/// withdrawing a submitted turn or keeping a detached waiter alive.
enum Response {
    /// Only a connection can follow them.
    #[cfg_attr(not(unix), allow(dead_code))]
    Events(Observer),
    /// The next update, once there is one.
    #[cfg_attr(not(unix), allow(dead_code))]
    Follow(oneshot::Receiver<Next>, Connection),
    Usage(Providers, Usage, Option<String>),
    Ready(Value),
    Page(conversation::Read),
    Last(conversation::Read),
    Callback(oneshot::Receiver<Result<Value, String>>),
    /// It comes once some work is done.
    Later(Pin<Box<dyn Future<Output = Reply> + Send>>),
    Turn(TurnReceipt),
}

impl Response {
    fn reply(self) -> PendingReply {
        match self {
            Self::Ready(value) => PendingReply::Ready(Ok(value)),
            Self::Events(..) => PendingReply::Ready(Err("events are a subscription".into())),
            Self::Follow(..) => PendingReply::Ready(Err("updates are a subscription".into())),
            Self::Page(read) => finish(read, |page| json!(page)),
            Self::Last(read) => finish(read, |page| json!(page.last_answer())),
            Self::Usage(providers, usage, refresh) => {
                PendingReply::waiting(
                    async move { Ok(json!(providers.usage(usage, refresh).await?)) },
                )
            }
            Self::Callback(rx) => {
                PendingReply::waiting(
                    async move { Ok(rx.await.map_err(|_| "operation cancelled")??) },
                )
            }
            Self::Later(reply) => PendingReply::Waiting(reply),
            Self::Turn(receipt) => {
                PendingReply::waiting(async move { Ok(json!(receipt.wait().await?)) })
            }
        }
    }
}

/// Finds the entry that `find` is about off the async threads, unless `cancel`
/// stops it.
fn search(
    records: &SessionTranscript,
    find: Find,
    cancel: CancellationToken,
) -> impl Future<Output = Reply> + Send + 'static {
    let find = records.find(find);
    async move {
        let search = move || find(&|| cancel.is_cancelled());
        let found = tokio::task::spawn_blocking(search).await;
        let found = found.map_err(|error| error.to_string())?;
        Ok(json!(found.ok_or("the transcript can't be read now")?))
    }
}

/// Storage the session did not have loaded is read off the async threads.
fn finish(read: conversation::Read, answer: fn(conversation::Page) -> Value) -> PendingReply {
    let storage = read.needs_storage();
    let finish = move || Ok(answer(read.finish()?));
    if !storage {
        return PendingReply::Ready(finish());
    }
    PendingReply::waiting(async move {
        tokio::task::spawn_blocking(finish)
            .await
            .map_err(|error| error.to_string())?
    })
}
