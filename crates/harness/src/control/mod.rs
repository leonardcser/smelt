//! Local controllers borrow neither the engine nor its event receiver. A bounded
//! mailbox brings commands to the owner of the live document, including while
//! that owner is waiting for a permission decision.

use crate::session_host::{
    inspect::{self, Providers},
    observe::Observer,
};
use smelt_control::wire::{Envelope, Operation, Reply};
use smelt_control::{approval, Decision, Request, SubmissionId, Usage};
mod socket;
#[cfg_attr(not(unix), path = "transport_unsupported.rs")]
mod transport;

use crate::session_host::operations::{self, ExitIntent, Submitted};
use crate::session_host::schedule::{self, Literal};

use crate::session_host::SessionFrontend;
use protocol::{DeliveryEvent, HistoryNote};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use smelt_control::public_status::LiveControl;
use smelt_core::host::{
    apply_controlled, ControlError, PendingReply, Review, SessionError, TurnReceipt, TurnReply,
};
use smelt_core::Core;
use smelt_session::conversation::{self, Query};
use smelt_session::turns::Submission;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};

const MAX_MESSAGE_BYTES: usize = 4096;
const MESSAGES_PER_MINUTE: usize = 8;

/// Counts one long request until its connection and the work it started end.
type WaitSlot = std::sync::Arc<OwnedSemaphorePermit>;

pub struct Call {
    envelope: Envelope,
    slot: Option<WaitSlot>,
    reply: oneshot::Sender<Result<Response, SessionError>>,
    flushed: Option<oneshot::Receiver<()>>,
}

/// What an endpoint takes from local processes.
#[derive(Clone, PartialEq, Eq)]
pub enum Access {
    /// Only another window for the user.
    Windows,
    /// Messages from other agents too.
    Messages,
    /// Everything. Whoever holds the key of `approver` answers permission
    /// requests; an empty one leaves them to the user.
    Control { approver: String },
}

/// Listens for as long as its process gives anyone access, whichever
/// conversation is open.
pub struct Endpoint {
    /// Scopes request IDs to this process: a signed answer never fits another.
    nonce: String,
    access: Access,
    approver_key: Option<[u8; 32]>,
    /// When the latest messages arrived.
    messages: VecDeque<Instant>,
    inbox: mpsc::Receiver<Call>,
    review: Option<Pending>,
    reviews: u64,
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

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

impl Endpoint {
    /// Reuse an existing listener only while it gives the same access. A
    /// failed change must not leave the old one in force.
    pub fn sync(slot: &mut Option<Self>, access: Option<Access>) -> Result<(), String> {
        if slot.as_ref().map(|endpoint| &endpoint.access) != access.as_ref() {
            *slot = None;
            *slot = access.map(Self::bind).transpose()?;
        }
        Ok(())
    }

    fn bind(access: Access) -> Result<Self, String> {
        let approver_key = match &access {
            Access::Control { approver } if !approver.is_empty() => {
                Some(approval::decode(approver)?)
            }
            _ => None,
        };
        let (tx, inbox) = mpsc::channel(32);
        Ok(Self {
            nonce: approval::encode(&random::<8>()?),
            access,
            approver_key,
            messages: VecDeque::new(),
            inbox,
            review: None,
            reviews: 0,
            _socket: socket::Listener::bind(tx).map_err(|e| e.to_string())?,
        })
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
        self.reviews += 1;
        let pending = self.review.insert(Pending {
            request: format!("{}:change:{}", self.nonce, self.reviews),
            generation,
            review,
        });
        Ok(pending.description())
    }

    pub fn controls(&self) -> bool {
        matches!(self.access, Access::Control { .. })
    }

    pub fn takes_messages(&self) -> bool {
        self.access != Access::Windows
    }

    pub fn status(&self, core: &Core) -> Option<LiveControl> {
        self.controls().then(|| LiveControl {
            approvals: self.approver_key.is_some(),
            requests: self
                .waiting(core.lua_generation)
                .requests(core)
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

    fn waiting(&self, generation: u64) -> Waiting {
        Waiting {
            nonce: self.nonce.clone(),
            change: self.review(generation).map(Pending::description),
        }
    }
}

/// What an approver can decide now.
struct Waiting {
    nonce: String,
    change: Option<Request>,
}

impl Waiting {
    /// Each request, with the handle of a tool call's dialog.
    fn requests(self, core: &Core) -> Vec<(Option<u64>, Request)> {
        let mut requests = Vec::new();
        for handle in core.confirms.handles() {
            let Some(entry) = core.confirms.get(handle) else {
                continue;
            };
            let request = Request::Tool {
                request: format!("{}:tool:{handle}", self.nonce),
                tool: entry.req.tool_name.clone(),
                args: entry.req.args.clone(),
                provider: entry.req.provider.clone(),
                access: entry.req.access,
            };
            requests.push((Some(handle), request));
        }
        requests.extend(self.change.map(|change| (None, change)));
        requests
    }
}

impl Call {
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
        } = self;
        if reply.is_closed() {
            return;
        }
        let caller = Caller {
            from,
            slot,
            remote: true,
        };
        let response =
            admitted(owner, &session, &operation).and_then(|()| dispatch(operation, owner, caller));
        let accepted = response.is_ok();
        let _ = reply.send(response);
        // Bound the grace period for writing acceptance before listener teardown.
        if let Some(flushed) = flushed.filter(|_| accepted) {
            let _ = tokio::time::timeout(Duration::from_secs(1), flushed).await;
        }
    }
}

/// Who asks for an operation.
struct Caller {
    /// The session it names itself.
    from: Option<String>,
    slot: Option<WaitSlot>,
    /// It reached the session through its endpoint. Otherwise it is Lua of the
    /// session itself, which runs with the authority of its task.
    remote: bool,
}

/// Whether the endpoint takes `operation` for the open conversation.
fn admitted(
    owner: &impl SessionFrontend,
    session: &str,
    operation: &Operation,
) -> Result<(), SessionError> {
    let endpoint = owner.runtime().control.as_ref();
    let endpoint = endpoint.ok_or("control disabled")?;
    if owner.session_id() != session {
        return Err(ControlError::UnknownSession.into());
    }
    let allowed = match operation {
        #[cfg(unix)]
        Operation::Attach(_) => true,
        Operation::Message { .. } => endpoint.takes_messages(),
        _ => endpoint.controls(),
    };
    allowed
        .then_some(())
        .ok_or_else(|| "the session does not accept control".into())
}

/// Run an operation for Lua of the session itself.
pub(crate) fn call(owner: &mut impl SessionFrontend, operation: Operation) -> PendingReply {
    let caller = Caller {
        from: Some(owner.session_id()),
        slot: None,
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
    let Caller { from, slot, remote } = caller;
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
        #[cfg(unix)]
        Operation::Attach(attach) => Ok(Response::Attach((attach, owner.windows()?))),
        Operation::Stop | Operation::Restart => {
            let intent = if matches!(operation, Operation::Restart) {
                ExitIntent::Restart
            } else {
                ExitIntent::Stop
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
        Operation::Commands => ready(json!(inspect::commands(owner)?)),
        Operation::Requests => {
            let endpoint = runtime.control.as_ref().ok_or("control disabled")?;
            let rows = endpoint.waiting(generation).requests(owner.core());
            ready(json!(rows
                .into_iter()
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
        Operation::Send { text, wait, key } => {
            let text = checked_text(text)?;
            let acknowledge = |submission| {
                Response::Ready(json!(smelt_control::Submission {
                    accepted: true,
                    submission,
                    key: key.clone()
                }))
            };
            let retry = key
                .clone()
                .map(|key| operations::retry_key(key, &text))
                .transpose()?;
            if let Some(retry) = &retry {
                if wait {
                    return Err("key requires wait: false".into());
                }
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
            submissions.track(submission, receipt.clone());
            let literal = Literal {
                text,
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
            Ok(if wait {
                Response::Turn(receipt)
            } else {
                acknowledge(id)
            })
        }
        Operation::Steer { text, .. } => {
            schedule::submit(
                owner,
                Literal {
                    text: checked_text(text)?,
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
            let (handle, pending) = endpoint
                .waiting(generation)
                .requests(owner.core())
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
                smelt_core::ConfirmChoice::Yes
            } else {
                smelt_core::ConfirmChoice::No
            };
            owner.answer_permission(handle, choice)?;
            Ok(accepted())
        }
    }
}

/// Only the connection waits. Dropping it releases the receiver without
/// withdrawing a submitted turn or keeping a detached waiter alive.
enum Response {
    /// Only a connection can follow them.
    #[cfg_attr(not(unix), allow(dead_code))]
    Events(Observer),
    /// The terminal follows on the connection, and goes to the owner's loop.
    #[cfg_attr(not(unix), allow(dead_code))]
    Attach(transport::Joining),
    Usage(Providers, Usage, Option<String>),
    Ready(Value),
    Page(conversation::Read),
    Last(conversation::Read),
    Callback(oneshot::Receiver<Result<Value, String>>),
    Turn(TurnReceipt),
}

impl Response {
    fn reply(self) -> PendingReply {
        match self {
            Self::Ready(value) => PendingReply::Ready(Ok(value)),
            Self::Events(..) => PendingReply::Ready(Err("events are a subscription".into())),
            Self::Attach(..) => PendingReply::Ready(Err("only a terminal can attach".into())),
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
