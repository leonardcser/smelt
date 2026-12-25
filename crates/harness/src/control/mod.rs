//! Local controllers borrow neither the engine nor its event receiver. A bounded
//! mailbox brings commands to the owner of the live document, including while
//! that owner is waiting for a permission decision.

use crate::session_host::{
    act::{self, Done},
    feed::{Follower, LastAction, Next},
    inspect::{self, Providers},
    observe::Observer,
    viewers::Presence,
};
use smelt_control::wire::{Envelope, Operation, Reply};
use smelt_control::{approval, Acted, Action, Decision, Request, SubmissionId, Usage};
mod socket;
#[cfg_attr(not(unix), path = "transport_unsupported.rs")]
mod transport;

use crate::session_host::operations::{self, ExitIntent, Submitted};
use crate::session_host::schedule::{self, Literal};

use crate::session_host::SessionFrontend;
use protocol::ask::{Approval, Ask, ConfirmChoice};
use protocol::feed::Earlier;
use protocol::{DeliveryEvent, HistoryNote};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use smelt_control::public_status::LiveControl;
use smelt_core::host::{
    apply_controlled, ControlError, PendingReply, Review, SessionError, TurnReceipt, TurnReply,
};
use smelt_core::lua::ApiCaller;
use smelt_core::Core;
use smelt_session::conversation::{self, Query};
use smelt_session::turns::Submission;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit};

const MAX_MESSAGE_BYTES: usize = 4096;
const MESSAGES_PER_MINUTE: usize = 8;

/// Counts one long request until its connection and the work it started end.
type WaitSlot = std::sync::Arc<OwnedSemaphorePermit>;

pub struct Call {
    envelope: Envelope,
    slot: Option<WaitSlot>,
    reply: oneshot::Sender<Result<Response, SessionError>>,
    flushed: Option<oneshot::Receiver<()>>,
    /// It comes on the connection of a viewer that is present.
    shows: bool,
    /// Of the connection it comes on.
    last_action: LastAction,
    /// Takes what a function it calls gives before the answer.
    parts: Option<ApiCaller>,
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
    _socket: socket::Listener,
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
    /// Listens, or stops to, and gives `access`. The UIs that show the session
    /// stay connected. After a failed change the endpoint is closed, so the old
    /// access is not in force.
    pub fn sync(slot: &mut Option<Self>, access: Option<Access>) -> Result<(), String> {
        let current = slot.take();
        let Some(access) = access else {
            return Ok(());
        };
        let endpoint = match current {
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
        Ok(Self {
            access: Access::Viewers,
            controlled,
            approver_key: None,
            messages: VecDeque::new(),
            inbox,
            review: None,
            _socket: socket::Listener::bind(tx, control).map_err(|e| e.to_string())?,
        })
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
            request: format!("{}:change:{review_id}", nonce()?),
            generation,
            review,
        });
        Ok(pending.description())
    }

    pub fn controls(&self) -> bool {
        matches!(self.access, Access::Control { .. })
    }

    pub fn takes_messages(&self) -> bool {
        self.access != Access::Viewers
    }

    pub fn status(&self, core: &Core) -> Option<LiveControl> {
        self.controls().then(|| LiveControl {
            approvals: self.approver_key.is_some(),
            requests: requests(
                core,
                self.review(core.lua_generation).map(Pending::description),
            )
            .into_iter()
            .map(|(_, request)| request.id().to_owned())
            .collect(),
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

/// What an approver can decide now: each request, with the handle of a tool
/// call's dialog.
fn requests(core: &Core, review: Option<Request>) -> Vec<(Option<u64>, Request)> {
    let mut requests = Vec::new();
    let Ok(nonce) = nonce() else {
        return requests;
    };
    for handle in core.confirms.handles() {
        let Some(entry) = core.confirms.get(handle) else {
            continue;
        };
        let request = Request::Tool {
            request: format!("{nonce}:tool:{handle}"),
            tool: entry.req.tool_name.clone(),
            args: entry.req.args.clone(),
            provider: entry.req.provider.clone(),
            access: entry.req.access,
        };
        requests.push((Some(handle), request));
    }
    requests.extend(review.map(|review| (None, review)));
    requests
}

/// Scopes request IDs to this process: an answer never fits another.
pub(crate) fn nonce() -> Result<&'static str, String> {
    static NONCE: OnceLock<String> = OnceLock::new();
    if NONCE.get().is_none() {
        let _ = NONCE.set(approval::encode(&random::<8>()?));
    }
    Ok(NONCE.get().expect("just set"))
}

/// The change that waits for its approver.
pub(crate) fn review(owner: &mut impl SessionFrontend) -> Option<Ask> {
    let generation = owner.core().lua_generation;
    let review = owner.runtime().control.as_ref()?.review(generation)?;
    Some(Ask::Change {
        request: review.request.clone(),
        operation: review.review.description(),
    })
}

impl Call {
    /// Whether the call only asks for what changes next. It changes nothing
    /// that the session shows.
    pub fn follows(&self) -> bool {
        matches!(self.envelope.operation, Operation::Follow { .. })
    }

    pub async fn serve(self, owner: &mut impl SessionFrontend) {
        let Self {
            envelope:
                Envelope {
                    session,
                    operation,
                    from,
                },
            slot,
            reply,
            flushed,
            shows,
            last_action,
            parts,
        } = self;
        if reply.is_closed() {
            return;
        }
        let caller = Caller {
            session: session.clone(),
            from,
            slot,
            shows,
            last_action,
            parts,
            remote: true,
        };
        let response = admitted(owner, &session, &operation, shows)
            .and_then(|()| dispatch(operation, owner, caller));
        let accepted = response.is_ok();
        let _ = reply.send(response);
        // Bound the grace period for writing acceptance before listener teardown.
        if let Some(flushed) = flushed.filter(|_| accepted) {
            let _ = tokio::time::timeout(Duration::from_secs(1), flushed).await;
        }
    }
}

/// Who asks for an operation, and of which session.
struct Caller {
    session: String,
    /// The session it names itself.
    from: Option<String>,
    slot: Option<WaitSlot>,
    /// It is the connection of a viewer that is present.
    shows: bool,
    last_action: LastAction,
    parts: Option<ApiCaller>,
    /// It reached the session through its endpoint. Otherwise it is Lua of the
    /// session itself, which runs with the authority of its task.
    remote: bool,
}

/// Whether `operation` is for controllers alone. A UI shows and does what the
/// session's own terminal does.
fn needs_control(operation: &Operation) -> bool {
    !matches!(
        operation,
        Operation::Follow { .. } | Operation::Act { .. } | Operation::Message { .. }
    )
}

/// Whether the endpoint takes `operation` for the open conversation. With
/// `shows` it comes from a UI that shows whatever is open.
fn admitted(
    owner: &impl SessionFrontend,
    session: &str,
    operation: &Operation,
    shows: bool,
) -> Result<(), SessionError> {
    let endpoint = owner.runtime().control.as_ref();
    let endpoint = endpoint.ok_or("control disabled")?;
    // Someone who follows the session that was open before learns that it moved.
    let follows = matches!(operation, Operation::Follow { .. });
    let goes_along = match operation {
        Operation::Act { action, .. } if shows => {
            let leaves = matches!(action, Action::Leave { .. } | Action::Present { .. });
            if owner.runtime().feed.sends_on() && !leaves {
                return Err("the terminal goes to another session".into());
            }
            // These are about the contents of the session the user saw.
            !matches!(action, Action::Call { .. } | Action::Rewind { .. })
        }
        _ => follows,
    };
    if owner.session_id() != session && !goes_along {
        if shows {
            return Err("the session started over meanwhile".into());
        }
        return Err(ControlError::UnknownSession.into());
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
pub(crate) fn call(owner: &mut impl SessionFrontend, operation: Operation) -> PendingReply {
    let caller = Caller {
        session: owner.session_id(),
        from: Some(owner.session_id()),
        slot: None,
        shows: false,
        last_action: LastAction::default(),
        parts: None,
        remote: false,
    };
    match dispatch(operation, owner, caller) {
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

/// Every change to the session goes through its owner, on the owner's loop.
fn dispatch(
    operation: Operation,
    owner: &mut impl SessionFrontend,
    caller: Caller,
) -> Result<Response, SessionError> {
    let Caller {
        session,
        from,
        slot,
        shows,
        last_action,
        parts,
        remote,
    } = caller;
    let generation = owner.core().lua_generation;
    let now = protocol::clock::unix_time_ms(owner.core().clock.as_ref());
    let runtime = owner.runtime();
    let ready = |value| Ok(Response::Ready(value));
    match operation {
        Operation::Get => ready(json!(inspect::snapshot(owner))),
        Operation::Models => ready(json!(inspect::models(owner.core()))),
        Operation::Providers => ready(json!(Providers::read(owner).list())),
        Operation::Modes => ready(json!(inspect::modes(owner))),
        Operation::Permissions => ready(json!(inspect::permissions(owner.core()))),
        Operation::Submissions => ready(json!(runtime.submissions())),
        Operation::Turn { turn } => ready(json!(runtime.turn(turn)?)),
        Operation::Turns { after, limit } => {
            ready(json!(runtime.open.document().turns().page(after, limit)?))
        }
        Operation::Usage { refresh } => {
            let session = runtime.open.session();
            let usage = Usage {
                tokens: session.session_usage.clone(),
                cost_usd: session.session_cost_usd,
                accounts: Default::default(),
            };
            Ok(Response::Usage(Providers::read(owner), usage, refresh))
        }
        Operation::Events => Ok(Response::Events(runtime.observe())),
        Operation::Follow {
            since,
            before,
            through,
            viewer,
        } => {
            let viewer = viewer.filter(|_| session == owner.session_id());
            let runtime = owner.runtime_mut();
            let presence = viewer.map(|viewer| runtime.viewers.join(viewer));
            let follower = Follower {
                session,
                since,
                earlier: before.map(|before| Earlier { before, through }),
                shows: shows || presence.is_some(),
                last_action,
            };
            let connection = Connection {
                _presence: presence,
                _follows: runtime.feed.connect(),
            };
            Ok(Response::Follow(runtime.feed.follow(follower)?, connection))
        }
        Operation::Stop { .. } | Operation::Restart => {
            let intent = match operation {
                Operation::Restart => ExitIntent::Restart,
                Operation::Stop { now: true } => ExitIntent::StopNow,
                _ => ExitIntent::Stop,
            };
            owner.check_exit(intent)?;
            owner.exit(intent)?;
            Ok(accepted())
        }
        Operation::Ask { text } => {
            let (tx, rx) = oneshot::channel();
            operations::ask(
                owner,
                checked_text(text)?,
                Box::new(move |result| {
                    let _slot = slot;
                    let _ = tx.send(result.map(Value::String));
                }),
            );
            Ok(Response::Callback(rx))
        }
        Operation::Submission { submission } => {
            ready(json!(runtime.submission(&submission)?.state()))
        }
        Operation::Wait { submission } => match runtime.submission(&submission)? {
            Submitted::Live(receipt) => Ok(Response::Turn(receipt)),
            Submitted::Settled(state) => {
                let answer = state.result().ok_or(ControlError::TurnRunning)??;
                ready(json!(answer))
            }
        },
        Operation::Withdraw { submission } => {
            let Submitted::Live(receipt) = runtime.submission(&submission)? else {
                return Err("submission is no longer active".into());
            };
            schedule::withdraw(owner, &receipt)?;
            Ok(accepted())
        }
        Operation::Messages {
            view,
            limit,
            before,
        } => {
            let read = Query::page(view, limit, before)?.live(runtime.open.document())?;
            Ok(Response::Page(read))
        }
        Operation::Last => Ok(Response::Last(Query::last().live(runtime.open.document())?)),
        Operation::Commands => ready(json!(inspect::commands(owner))),
        Operation::Requests => {
            let endpoint = runtime.control.as_ref().ok_or("control disabled")?;
            let review = endpoint.review(generation).map(Pending::description);
            let requests = requests(owner.core(), review).into_iter();
            ready(json!(requests
                .map(|(_, request)| request)
                .collect::<Vec<_>>()))
        }
        Operation::Steer { turn, .. } | Operation::Cancel { turn }
            if runtime.turns.running_id() != Some(turn) =>
        {
            Err(ControlError::StaleTurn.into())
        }
        Operation::Cancel { .. } => {
            owner.cancel_turn();
            Ok(accepted())
        }
        Operation::Act { action, key } => {
            // Any other operation answers with something, so it runs again.
            let once = match &action {
                Action::Operation { operation } => matches!(**operation, Operation::Change(_)),
                _ => true,
            };
            let response = if once && owner.runtime_mut().keys.repeats(key.clone()) {
                Response::Ready(json!(Acted::default()))
            } else if let Action::Operation { operation } = action {
                if operation.streams() || matches!(*operation, Operation::Act { .. }) {
                    return Err("this operation is a request of its own".into());
                }
                let caller = Caller {
                    shows: false,
                    last_action: last_action.clone(),
                    session,
                    from,
                    slot,
                    parts: None,
                    remote: false,
                };
                dispatch(*operation, owner, caller)?
            } else {
                match act::act(owner, action, parts)? {
                    Done::Now(acted) => Response::Ready(json!(acted)),
                    Done::Later(acted) => Response::Acting(acted),
                }
            };
            if let Some(key) = key {
                owner.runtime_mut().feed.acted(&last_action, key);
            }
            Ok(response)
        }
        _ if runtime.open.is_read_only() => Err("session is read-only".into()),
        Operation::Change(change) if !remote => {
            smelt_core::lua::apply_change(owner, change)?;
            Ok(accepted())
        }
        Operation::Change(change) => {
            let Some(review) = smelt_core::lua::with_control(|| apply_controlled(owner, change))?
            else {
                return Ok(accepted());
            };
            let endpoint = owner.runtime_mut().control.as_mut();
            let request = endpoint
                .ok_or("control disabled")?
                .request_review(generation, review)?;
            ready(json!(request))
        }
        Operation::Message { from, text } => {
            let note = message_note(from, text)?;
            if let Some(endpoint) = &mut owner.runtime_mut().control {
                endpoint.admit_message(Instant::now())?;
            }
            owner.deliver(note)?;
            if remote {
                owner.input_queued();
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
            let busy = owner.active_run().is_some();
            let lua = owner.lua();
            owner.scope(|| lua.run_control_command(command, args, busy, reply))?;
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
                .map(|key| operations::retry_key(key, &content))
                .transpose()?;
            if let Some(retry) = &retry {
                if let Some(existing) = runtime.repeated(retry)? {
                    return Ok(acknowledge(existing));
                }
            }
            let (reply, receipt) = TurnReply::channel();
            let id = SubmissionId::new(u64::from_be_bytes(random()?));
            // Known before it is queued: an idle owner may start it at once.
            let submissions = &mut owner.runtime_mut().submissions;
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
            if let Err(error) = schedule::submit(owner, literal) {
                owner.runtime_mut().submissions.forget(&id);
                return Err(error.into());
            }
            // Lua of this session returns before its loop starts the turn.
            if remote {
                owner.input_queued();
            }
            Ok(acknowledge(id))
        }
        Operation::Steer { text, .. } => {
            schedule::submit(
                owner,
                Literal {
                    content: protocol::Content::text(checked_text(text)?),
                    sent_at_ms: now,
                    reply: None,
                },
            )?;
            Ok(accepted())
        }
        Operation::Answer {
            request,
            allow,
            signature,
        } => {
            let session = owner.session_id();
            let endpoint = owner.runtime().control.as_ref();
            let endpoint = endpoint.ok_or("control disabled")?;
            let key = endpoint.approver_key.ok_or("external approvals disabled")?;
            let review = endpoint.review(generation).map(Pending::description);
            let (handle, pending) = requests(owner.core(), review)
                .into_iter()
                .find(|(_, pending)| pending.id() == request)
                .ok_or("request is no longer pending")?;
            approval::verify(key, &session, &pending, allow, &signature)?;
            let Some(handle) = handle else {
                let review = owner.runtime_mut().control.as_mut();
                let review = review.and_then(|endpoint| endpoint.review.take());
                if let Some(pending) = review.filter(|_| allow) {
                    smelt_core::lua::with_control(|| pending.review.approve(owner))?;
                }
                return Ok(accepted());
            };
            let choice = if allow {
                ConfirmChoice::Yes
            } else {
                ConfirmChoice::No
            };
            owner.answer_permission(
                handle,
                Approval {
                    choice,
                    message: None,
                },
            )?;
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
    /// What a user did from a UI elsewhere.
    Acting(Pin<Box<dyn Future<Output = Result<Acted, String>> + Send>>),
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
            Self::Acting(acted) => PendingReply::waiting(async move { Ok(json!(acted.await?)) }),
            Self::Turn(receipt) => {
                PendingReply::waiting(async move { Ok(json!(receipt.wait().await?)) })
            }
        }
    }
}

/// Storage the owner did not have loaded is read off the async threads.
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
