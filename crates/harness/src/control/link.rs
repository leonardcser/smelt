//! A UI linked to a session on the same thread, for tests of both. What each
//! says reaches the other whenever the test lets it, without a connection.
use super::socket::{Answering, Speaker};
use super::{Call, Endpoint, Operation, Response};
use crate::session::feed::Next;
use crate::session::Session;
use futures_util::stream::{FuturesUnordered, StreamExt};
use smelt_control::wire::{self, Part, Say};
use smelt_control::{Action, Answers, Delivery, Followed, Orders, Viewer};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::DropGuard;

/// The session's end of the link.
pub struct Link {
    speaker: Speaker,
    viewer: Viewer,
    orders: Orders,
    at: wire::Following,
    /// The entries that the UI wants could not be read. They are read again
    /// once it asks again, since nobody waits here.
    unread: bool,
    update: Option<Following>,
    /// The session knows of the UI for as long as this exists.
    connection: Option<super::Connection>,
    asked: FuturesUnordered<Answering>,
    /// What the session answered, until the UI saw what it did.
    answered: VecDeque<Delivery>,
    answers: HashMap<u64, Waiting>,
    parts: (mpsc::UnboundedSender<Part>, mpsc::UnboundedReceiver<Part>),
}

type Following = oneshot::Receiver<Next>;

struct Waiting {
    /// Lua of the UI waits for it with a job.
    operation: bool,
    answers: Answers,
    _waits: DropGuard,
}

/// What `future` has by now. It is polled again on the next step, so nobody
/// needs to wake it. One step may poll far more often than tokio lets a task
/// do before it must yield, which would make a ready future look pending.
fn now<F: Future + Unpin>(future: &mut F) -> Option<F::Output> {
    let mut context = Context::from_waker(Waker::noop());
    match pin!(tokio::task::unconstrained(future)).poll(&mut context) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

/// What `future` has once other threads did their part.
fn finished<F: Future + Unpin>(future: &mut F) -> F::Output {
    loop {
        if let Some(output) = now(future) {
            return output;
        }
        std::thread::yield_now();
    }
}

impl Link {
    /// Links the UI `viewer`, which says `orders`, to `session`.
    pub fn new(session: &mut Session, viewer: Viewer, orders: Orders) -> Self {
        Self {
            speaker: connect(session),
            viewer,
            orders,
            at: wire::Following::default(),
            unread: false,
            update: None,
            connection: None,
            asked: FuturesUnordered::new(),
            answered: VecDeque::new(),
            answers: HashMap::new(),
            parts: mpsc::unbounded_channel(),
        }
    }

    /// Goes on with `session`, which runs the same session after a restart.
    pub fn reconnect(&mut self, session: &mut Session) {
        self.speaker = connect(session);
        self.connection = None;
        self.update = None;
    }

    /// Has the session do what the UI said since the last step, and passes on
    /// what the functions that it calls gave. Returns whether there was anything.
    pub fn listen(&mut self, session: &mut Session) -> bool {
        let mut heard = false;
        while let Some(order) = self.orders.take() {
            heard = true;
            if self.at.say(&order.say) {
                self.update = None;
            }
            match order.say {
                Say::Act {
                    id, action, key, ..
                } => {
                    let (operation, search) = match &action {
                        Action::Operation { operation } => {
                            let search = matches!(**operation, Operation::FindEntry(_));
                            (!search, search)
                        }
                        _ => (false, false),
                    };
                    let (call, mut answer, waits) =
                        self.speaker.ask(id, action, key, &self.parts.0);
                    if let Some(answers) = order.answers {
                        let waiting = Waiting {
                            operation,
                            answers,
                            _waits: waits,
                        };
                        self.answers.insert(id, waiting);
                    }
                    serve(call, session);
                    if search {
                        answer = Box::pin(std::future::ready(finished(&mut answer)));
                    }
                    self.asked.push(answer);
                }
                Say::Forget { id } => drop(self.answers.remove(&id)),
                Say::Earlier(_) | Say::Later { .. } | Say::At { .. } => self.unread = false,
                Say::Watch { .. } | Say::StartOver => {}
            }
        }
        while let Ok(Part { part_of, part }) = self.parts.1.try_recv() {
            heard = true;
            if let Some(asked) = self.answers.get_mut(&part_of) {
                asked.answers.part(part);
            }
        }
        heard
    }

    /// How many operations of the UI the session did not answer yet.
    pub fn unanswered(&self) -> usize {
        self.answers
            .values()
            .filter(|asked| asked.operation)
            .count()
    }

    /// What the session has to show since the last update, and then its answers
    /// from before.
    pub fn next(&mut self, session: &mut Session) -> Option<Followed> {
        while let Some(Some(answer)) = now(&mut self.asked.next()) {
            if let Some(asked) = self.answers.remove(&answer.answer) {
                let answered = Delivery::new(asked.answers, answer.reply);
                self.answered.push_back(answered);
            }
        }
        if self.update.is_none() {
            self.update = Some(self.follow(session));
        }
        session.publish_feed();
        let Ok(update) = self.update.as_mut()?.try_recv() else {
            return self.answered.pop_front().map(Followed::Answered);
        };
        let update = update.finish_here();
        self.update = None;
        self.at.take(&update);
        self.unread = self.at.wanted.is_some();
        Some(update.into())
    }

    fn follow(&mut self, session: &mut Session) -> Following {
        let viewer = self.connection.is_none().then(|| self.viewer.clone());
        let mut at = self.at.clone();
        at.wanted = at.wanted.filter(|_| !self.unread);
        let operation = Operation::Follow(wire::Subscriber { at, viewer });
        let (call, mut response) = self.speaker.call(operation);
        serve(call, session);
        match response.try_recv() {
            Ok(Ok(Response::Follow(update, connection))) => {
                self.connection.get_or_insert(connection);
                update
            }
            _ => panic!("the session cannot be followed"),
        }
    }
}

/// Lets a UI talk to `session`.
fn connect(session: &mut Session) -> Speaker {
    let (_, inbox) = mpsc::channel(1);
    let endpoint = Endpoint::new(inbox, watch::Sender::new(false), None);
    session.clients.control = Some(endpoint);
    Speaker {
        session: session.conversation.id().to_owned(),
        shows: true,
        ..Speaker::default()
    }
}

/// Calls that need no connection never wait.
fn serve(call: Call, session: &mut Session) {
    let served = now(&mut Box::pin(call.serve(session)));
    served.expect("the session serves a call at once");
}
