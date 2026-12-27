//! Following a session, across lost connections and restarts of its process.
use crate::client::request_key;
use crate::local::HANDOVER;
use crate::remote::RETRY_HOST;
use crate::stream::{Next, Stream};
use crate::wire::{Following, Operation, Reply, Say, Subscriber};
use crate::{Acted, Action, Client, ControlError, SessionError, Viewer};
use protocol::feed::{Ended, Moved, Update, Wanted};
use serde_json::Value;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout, Instant};

/// How long to wait before looking for a lost session again.
const RETRY: Duration = Duration::from_millis(100);

/// How long to look for a session on this machine that is gone without a word.
/// One that hands over or restarts says so first.
const VANISHED: Duration = Duration::from_millis(300);

/// How long a session that said it restarts may take to load.
const RESTART: Duration = Duration::from_secs(60);

/// How often to look for a session that is yet to start: soon again at first and
/// after its user did something, and then ever less.
const START_SOONEST: Duration = Duration::from_millis(20);
const START_LATEST: Duration = Duration::from_secs(5);

/// The updates of one session, in order and without gaps. Apply them to a
/// [`Mirror`](protocol::feed::Mirror) to hold what the session holds.
pub struct Follow {
    client: Client,
    /// What the caller has and asks for.
    at: Following,
    source: Option<Stream>,
    /// Updates before the one that starts over tell nothing.
    starts_over: bool,
    /// The UI that follows, if one does.
    viewer: Option<Viewer>,
    /// The caller knows that the connection is lost.
    lost: bool,
    /// Nothing follows.
    over: bool,
    /// Someone else starts the session, whenever that is.
    awaits_start: bool,
    /// Since when nobody runs the session.
    missing: Option<Instant>,
    /// How long someone may take to run it again.
    patience: Duration,
    handle: FollowHandle,
    orders: Orders,
    /// What the session did not answer yet, in order.
    asked: VecDeque<Order>,
}

#[derive(Debug)]
pub enum Followed {
    Update(Box<Update>),
    /// The session answered something that was asked. The updates before show
    /// what it did.
    Answered(Delivery),
    /// The connection is lost. Updates go on once it is back.
    Lost,
    /// Its UIs show another session next. Nothing follows.
    Moved(Moved),
    /// Its process ended. Updates go on only if it restarts.
    Ended(Ended),
}

/// An answer on its way to whoever asked, who gets it once this is dropped. Drop
/// it after the updates that came before are applied.
#[derive(Debug)]
pub struct Delivery(Option<(Answers, Reply)>);

impl Delivery {
    #[doc(hidden)]
    pub fn new(answers: Answers, reply: Reply) -> Self {
        Self(Some((answers, reply)))
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        if let Some((answers, reply)) = self.0.take() {
            answers.done(reply);
        }
    }
}

impl From<Update> for Followed {
    fn from(mut update: Update) -> Self {
        if let Some(moved) = update.moved.take() {
            return Self::Moved(moved);
        }
        match update.ended.take() {
            Some(ended) => Self::Ended(ended),
            None => Self::Update(Box::new(update)),
        }
    }
}

/// What a follower does while it follows. Everything reaches the session in
/// order, on the connection that shows it, as soon as someone awaits
/// [`Follow::next`] and there is one.
#[derive(Clone)]
pub struct FollowHandle {
    session: String,
    orders: mpsc::UnboundedSender<Order>,
    /// The ID of the last request.
    sequence: Arc<AtomicU64>,
}

/// What the clones of a [`FollowHandle`] say, for whoever talks to the session.
#[doc(hidden)]
pub struct Orders {
    said: mpsc::UnboundedReceiver<Order>,
    /// What waits for a connection.
    waiting: VecDeque<Order>,
}

impl Orders {
    /// Cancel safe.
    async fn next(&mut self) -> Option<Order> {
        match self.waiting.pop_front() {
            Some(order) => Some(order),
            None => self.said.recv().await,
        }
    }

    /// Returns once something else is said, which then waits. Cancel safe.
    async fn more(&mut self) {
        let order = self.said.recv().await;
        self.waiting.extend(order);
    }

    /// What was said already.
    pub fn take(&mut self) -> Option<Order> {
        let waiting = self.waiting.pop_front();
        waiting.or_else(|| self.said.try_recv().ok())
    }
}

/// One thing to say to the session.
#[doc(hidden)]
pub struct Order {
    pub say: Say,
    /// Who waits for the answer.
    pub answers: Option<Answers>,
}

/// Where what comes back from an action goes. It hears that the session is out
/// of reach when nobody answers.
#[doc(hidden)]
pub struct Answers(Option<Box<dyn FnMut(Answered) + Send>>);

impl Answers {
    fn new(hear: impl FnMut(Answered) + Send + 'static) -> Self {
        Self(Some(Box::new(hear)))
    }

    pub fn part(&mut self, part: Value) {
        if let Some(hear) = &mut self.0 {
            hear(Answered::Part(part));
        }
    }

    fn done(mut self, reply: Reply) {
        if let Some(mut hear) = self.0.take() {
            hear(Answered::Done(reply));
        }
    }
}

impl std::fmt::Debug for Answers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Answers")
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        if let Some(mut hear) = self.0.take() {
            hear(Answered::Done(Err(ControlError::Disconnected.into())));
        }
    }
}

/// What comes back from an [`Action`].
#[derive(Debug)]
pub enum Answered {
    /// The function it calls called a callback: `{callback, args}`.
    Part(Value),
    /// It is done.
    Done(Reply),
}

/// Something that the session does for the answer alone. Dropping this stops it.
pub struct Calling {
    id: u64,
    orders: mpsc::UnboundedSender<Order>,
}

impl Drop for Calling {
    fn drop(&mut self) {
        let say = Say::Forget { id: self.id };
        let _ = self.orders.send(Order { say, answers: None });
    }
}

/// An action that the session was asked to do. It happens without anybody
/// waiting for it too, unless it [is for its answer](Action::is_for_its_answer).
pub(crate) struct Doing {
    answers: mpsc::UnboundedReceiver<Answered>,
    _calling: Option<Calling>,
}

impl Doing {
    /// What comes next, until it is done. Cancel safe.
    pub(crate) async fn next(&mut self) -> Answered {
        let next = self.answers.recv().await;
        next.unwrap_or(Answered::Done(Err(ControlError::Disconnected.into())))
    }

    async fn done(mut self) -> Reply {
        loop {
            if let Answered::Done(reply) = self.next().await {
                return reply;
            }
        }
    }
}

impl Order {
    /// Whether it is the request `id`.
    fn asks(&self, id: u64) -> bool {
        matches!(&self.say, Say::Act { id: own, .. } if *own == id)
    }

    /// Whether the session can hear it twice and still does it once.
    fn repeats(&self) -> bool {
        match &self.say {
            Say::Act { action, key, .. } => match action {
                Action::Call { .. } => false,
                Action::Operation { operation } if operation.only_reads() => true,
                Action::Operation { operation } => {
                    key.is_some() && matches!(**operation, Operation::Change(_))
                }
                _ => key.is_some(),
            },
            _ => false,
        }
    }
}

impl FollowHandle {
    /// What a follower of `session` says, and where it arrives.
    #[doc(hidden)]
    fn new(session: &str) -> (Self, Orders) {
        let (orders, said) = mpsc::unbounded_channel();
        let handle = Self {
            session: session.to_owned(),
            orders,
            sequence: Arc::default(),
        };
        let orders = Orders {
            said,
            waiting: VecDeque::new(),
        };
        (handle, orders)
    }

    /// Do what a user does, after everything asked before.
    pub fn act(
        &self,
        action: Action,
    ) -> impl Future<Output = Result<Acted, SessionError>> + Send + 'static {
        self.act_named(action).1
    }

    /// The same as [`act`](Self::act), with the key by which
    /// [`Update::changed`](protocol::feed::Update::changed) names the action.
    pub fn act_named(
        &self,
        action: Action,
    ) -> (
        String,
        impl Future<Output = Result<Acted, SessionError>> + Send + 'static,
    ) {
        let key = request_key();
        let doing = self.ask(action, Some(key.clone()));
        let acted = async {
            serde_json::from_value(doing.done().await?)
                .map_err(|error| format!("invalid session response: {error}").into())
        };
        (key, acted)
    }

    /// Run one operation with the authority of the user.
    pub fn call(&self, operation: Operation) -> impl Future<Output = Reply> + Send + 'static {
        let operation = Box::new(operation);
        self.ask(Action::Operation { operation }, None).done()
    }

    /// Call the function `smelt.<function>` of the session. An argument
    /// `{"$callback": n}`, at any depth, is a function there. `hear` gets each
    /// call of one as a part, which has no result, and then what the function
    /// returned.
    pub fn call_function(
        &self,
        function: String,
        args: Vec<Value>,
        hear: impl FnMut(Answered) + Send + 'static,
    ) -> Calling {
        let id = self.order(Action::Call { function, args }, None, Answers::new(hear));
        Calling {
            id,
            orders: self.orders.clone(),
        }
    }

    pub(crate) fn ask(&self, action: Action, key: Option<String>) -> Doing {
        let (heard, answers) = mpsc::unbounded_channel();
        let stops = action.is_for_its_answer();
        let hear = move |answered| {
            let _ = heard.send(answered);
        };
        let id = self.order(action, key, Answers::new(hear));
        let orders = self.orders.clone();
        Doing {
            answers,
            _calling: stops.then(|| Calling { id, orders }),
        }
    }

    /// Has the session do `action`. Returns the ID of the request.
    fn order(&self, action: Action, key: Option<String>, answers: Answers) -> u64 {
        let id = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let session = self.session.clone();
        let _ = self.orders.send(Order {
            say: Say::Act {
                id,
                session,
                action,
                key,
            },
            answers: Some(answers),
        });
        id
    }

    pub(crate) fn say(&self, say: Say) {
        let _ = self.orders.send(Order { say, answers: None });
    }

    /// Tell the session how the UI that follows is now.
    pub fn present(&self, viewer: Viewer) {
        self.say(Say::Act {
            id: 0,
            session: self.session.clone(),
            action: Action::Present { viewer },
            key: None,
        });
    }

    /// Bring the page of entries `wanted` with an update, once they can be read,
    /// in place of any that did not arrive.
    pub fn fetch(&self, wanted: Wanted) {
        self.say(wanted.into());
    }

    /// Bring the transcript of the agent whose session is `agent` with the
    /// updates too, from its start, and that of no other.
    pub fn watch_agent(&self, agent: Option<String>) {
        self.say(Say::Watch { agent });
    }

    /// Get everything again, after an update that did not apply.
    pub fn start_over(&self) {
        self.say(Say::StartOver);
    }
}

impl Follow {
    pub(crate) fn new(client: Client, viewer: Option<Viewer>) -> Self {
        let (handle, orders) = FollowHandle::new(client.session());
        Self {
            handle,
            orders,
            asked: VecDeque::new(),
            client,
            at: Following::default(),
            source: None,
            starts_over: false,
            viewer,
            // Nobody waits for word that it is not connected yet.
            lost: true,
            over: false,
            awaits_start: false,
            missing: None,
            patience: HANDOVER,
        }
    }

    pub(crate) async fn open(client: Client, follower: Subscriber) -> Result<Self, SessionError> {
        let source = client.updates(follower.clone()).await?;
        let Subscriber { at, viewer } = follower;
        Ok(Self {
            at,
            source: Some(source),
            lost: false,
            ..Self::new(client, viewer)
        })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The UI that follows, if it is one.
    pub fn viewer(&self) -> Option<&Viewer> {
        self.viewer.as_ref()
    }

    /// What was said, for a test that answers it without a connection.
    #[doc(hidden)]
    pub fn into_orders(self) -> Orders {
        self.orders
    }

    /// Wait for the session, which someone else starts, however long that takes.
    pub fn await_start(&mut self) {
        self.awaits_start = true;
    }

    /// What the follower does meanwhile, from any task.
    pub fn handle(&self) -> FollowHandle {
        self.handle.clone()
    }

    fn take_order(&mut self, order: Order) {
        self.at.say(&order.say);
        match &order.say {
            // A new connection says it by itself.
            Say::Act {
                action: Action::Present { viewer },
                ..
            } => self.viewer = Some(viewer.clone()),
            Say::Forget { id } => {
                let Some(asked) = self.asked.iter().position(|asked| asked.asks(*id)) else {
                    return;
                };
                self.asked.remove(asked);
            }
            Say::StartOver => self.starts_over = self.source.is_some(),
            _ => {}
        }
        if let Some(source) = &mut self.source {
            source.say(order.say.clone());
        }
        if order.answers.is_some() {
            self.asked.push_back(order);
        }
    }

    /// Asks again what the last connection left without an answer.
    fn ask_again(&mut self, source: &mut Stream) {
        self.asked.retain(Order::repeats);
        for asked in &self.asked {
            source.say(asked.say.clone());
        }
    }

    /// Returns when it is time to look again for a session that is yet to
    /// start. Cancel safe.
    async fn rest_until_start(&mut self) {
        let waited = self.missing.get_or_insert_with(Instant::now).elapsed();
        let rest = (waited / 10).clamp(START_SOONEST, START_LATEST);
        if timeout(rest, self.orders.more()).await.is_ok() {
            self.missing = None;
        }
    }

    /// What happened next, or `None` once nobody runs the session any more.
    /// Cancel safe.
    pub async fn next(&mut self) -> Result<Option<Followed>, SessionError> {
        if self.over {
            return Ok(None);
        }
        loop {
            if let Some(source) = &mut self.source {
                let next = tokio::select! {
                    biased;
                    Some(order) = self.orders.next() => {
                        self.take_order(order);
                        continue;
                    }
                    next = source.next() => next?,
                };
                match next {
                    Next::Value(value) => match self.take(value)? {
                        Some(followed) => return Ok(Some(followed)),
                        None => continue,
                    },
                    Next::Answer { id, reply } => {
                        let asked = self.asked.iter().position(|asked| asked.asks(id));
                        let asked = asked.and_then(|at| self.asked.remove(at));
                        let Some(answers) = asked.and_then(|asked| asked.answers) else {
                            continue;
                        };
                        let answered = Followed::Answered(Delivery::new(answers, reply));
                        return Ok(Some(answered));
                    }
                    Next::Part { id, part } => {
                        let asked = self.asked.iter_mut().find(|asked| asked.asks(id));
                        if let Some(answers) = asked.and_then(|asked| asked.answers.as_mut()) {
                            answers.part(part);
                        }
                        continue;
                    }
                    Next::Gone => {
                        self.finish();
                        return Ok(None);
                    }
                    Next::Lost => {
                        self.source = None;
                        if !std::mem::replace(&mut self.lost, true) {
                            return Ok(Some(Followed::Lost));
                        }
                    }
                }
            }
            let follower = Subscriber {
                at: self.at.clone(),
                viewer: self.viewer.clone(),
            };
            match self.client.updates(follower).await {
                Ok(mut source) => {
                    self.ask_again(&mut source);
                    self.source = Some(source);
                    self.starts_over = false;
                    self.missing = None;
                }
                Err(error) => match (error, self.client.host().is_here()) {
                    // It would refuse the same request again.
                    (
                        error @ SessionError::Control(
                            ControlError::Outdated | ControlError::Unsupported,
                        ),
                        _,
                    ) => return Err(error),
                    _ if self.awaits_start => self.rest_until_start().await,
                    (SessionError::Control(ControlError::UnknownSession), _)
                    | (SessionError::Control(ControlError::Disconnected), true) => {
                        let missing = *self.missing.get_or_insert_with(Instant::now);
                        if missing.elapsed() >= self.patience {
                            self.asked.clear();
                            return Ok(None);
                        }
                        sleep(RETRY).await;
                    }
                    // The host cannot be reached now.
                    (_, false) => {
                        self.missing = None;
                        sleep(RETRY_HOST).await;
                    }
                    (error, true) => return Err(error),
                },
            }
        }
    }

    /// Tells what an update means to whoever follows, if anything.
    fn take(&mut self, mut value: Value) -> Result<Option<Followed>, SessionError> {
        // Another machine wraps it in a notification.
        if matches!(self.source, Some(Stream::Remote(_))) {
            value = value["update"].take();
        }
        let update: Update = serde_json::from_value(value)
            .map_err(|error| format!("invalid session update: {error}"))?;
        let update = match Followed::from(update) {
            Followed::Update(update) => update,
            Followed::Moved(moved) => {
                self.finish();
                return Ok(Some(Followed::Moved(moved)));
            }
            Followed::Ended(ended) => {
                self.source = None;
                self.lost = true;
                self.patience = RESTART;
                if !ended.restarts {
                    self.finish();
                }
                return Ok(Some(Followed::Ended(ended)));
            }
            other => return Ok(Some(other)),
        };
        if self.starts_over && !update.reset {
            return Ok(None);
        }
        self.starts_over = false;
        self.awaits_start = false;
        self.lost = false;
        self.patience = match self.client.host().is_here() {
            true => VANISHED,
            // It may have said so while the host was out of reach.
            false => HANDOVER,
        };
        self.at.take(&update);
        Ok(Some(Followed::Update(update)))
    }

    /// Nothing follows, and nobody answers any more.
    fn finish(&mut self) {
        self.over = true;
        self.source = None;
        self.asked.clear();
    }
}
