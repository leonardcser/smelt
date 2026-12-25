//! Following a session, across lost connections and restarts of its process.
use crate::client::request_key;
use crate::local::HANDOVER;
use crate::remote::RETRY_HOST;
use crate::stream::{Next, Stream};
use crate::wire::{Operation, Reply, Say};
use crate::{Acted, Action, Client, ControlError, SessionError, Viewer};
use protocol::feed::{Cursor, Earlier, Ended, Moved, Update};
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
    /// What the caller has.
    cursor: Option<Cursor>,
    source: Option<Stream>,
    /// The entries before this one are asked for.
    before: Option<u64>,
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
    orders: mpsc::UnboundedReceiver<Order>,
    /// What the session did not answer yet, in order.
    asked: VecDeque<Asked>,
}

#[derive(Debug)]
pub enum Followed {
    Update(Update),
    /// The connection is lost. Updates go on once it is back.
    Lost,
    /// Its user went to another session. A UI follows it there, unless another
    /// process runs it. Otherwise nothing follows.
    Moved(Moved),
    /// Its process ended. Updates go on only if it restarts.
    Ended(Ended),
}

/// What a follower does while it follows. Everything reaches the session in
/// order, on the connection that shows it, as soon as someone awaits
/// [`Follow::next`] and there is one.
#[derive(Clone)]
pub struct FollowHandle {
    /// The session that the caller sees.
    session: String,
    orders: mpsc::UnboundedSender<Order>,
    /// The ID of the last request.
    sequence: Arc<AtomicU64>,
}

enum Order {
    Act(Asked),
    Forget(u64),
    Present(Viewer),
    Earlier(Earlier),
    StartOver,
}

struct Asked {
    id: u64,
    session: String,
    action: Action,
    key: Option<String>,
    answers: mpsc::UnboundedSender<Answered>,
    /// The session may have heard it.
    said: bool,
}

/// What comes back from an [`Action`].
#[derive(Debug)]
pub enum Answered {
    /// The function it calls called a callback: `{callback, args}`.
    Part(Value),
    /// It is done.
    Done(Reply),
}

/// An action that the session was asked to do. Dropping it stops a call to a
/// function. Everything else happens anyway.
pub struct Doing {
    id: u64,
    answers: mpsc::UnboundedReceiver<Answered>,
    orders: mpsc::UnboundedSender<Order>,
    stops: bool,
}

impl Doing {
    /// What comes next, until it is done. Cancel safe.
    pub async fn next(&mut self) -> Answered {
        let next = self.answers.recv().await;
        let next = next.unwrap_or(Answered::Done(Err(ControlError::Disconnected.into())));
        if matches!(next, Answered::Done(_)) {
            self.stops = false;
        }
        next
    }

    pub(crate) async fn done(mut self) -> Reply {
        loop {
            if let Answered::Done(reply) = self.next().await {
                return reply;
            }
        }
    }
}

impl Drop for Doing {
    fn drop(&mut self) {
        if self.stops {
            let _ = self.orders.send(Order::Forget(self.id));
        }
    }
}

impl Asked {
    /// Whether the session can hear it twice and still does it once.
    fn repeats(&self) -> bool {
        match &self.action {
            Action::Call { .. } => false,
            Action::Operation { operation } => {
                operation.reads_saved() || matches!(**operation, Operation::Change(_))
            }
            _ => true,
        }
    }

    fn say(&self) -> Say {
        Say::Act {
            id: self.id,
            session: self.session.clone(),
            action: self.action.clone(),
            key: self.key.clone(),
        }
    }
}

impl FollowHandle {
    /// The same for a caller that sees `session` now.
    pub fn in_session(&self, session: &str) -> Self {
        Self {
            session: session.to_owned(),
            ..self.clone()
        }
    }

    /// Do what a user does, after everything asked before.
    ///
    /// When the session starts over meanwhile, a message goes to the one that
    /// took its place. What is about the contents of the old one fails.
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
    /// `{"$callback": n}`, at any depth, is a function there, whose calls
    /// arrive as parts. They have no result.
    pub fn call_function(&self, function: String, args: Vec<Value>) -> Doing {
        self.ask(Action::Call { function, args }, None)
    }

    pub(crate) fn ask(&self, action: Action, key: Option<String>) -> Doing {
        let (answers, answered) = mpsc::unbounded_channel();
        let id = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let stops = matches!(action, Action::Call { .. });
        let _ = self.orders.send(Order::Act(Asked {
            id,
            session: self.session.clone(),
            action,
            key,
            answers,
            said: false,
        }));
        Doing {
            id,
            answers: answered,
            orders: self.orders.clone(),
            stops,
        }
    }

    /// Tell the session how the UI that follows is now.
    pub fn present(&self, viewer: Viewer) {
        let _ = self.orders.send(Order::Present(viewer));
    }

    /// See [`Follow::fetch_earlier`].
    pub fn fetch_earlier(&self, earlier: Earlier) {
        let _ = self.orders.send(Order::Earlier(earlier));
    }

    /// See [`Follow::start_over`].
    pub fn start_over(&self) {
        let _ = self.orders.send(Order::StartOver);
    }
}

impl Follow {
    pub(crate) fn new(client: Client, viewer: Option<Viewer>) -> Self {
        let (orders, taken) = mpsc::unbounded_channel();
        Self {
            handle: FollowHandle {
                session: client.session().to_owned(),
                orders,
                sequence: Arc::default(),
            },
            orders: taken,
            asked: VecDeque::new(),
            client,
            cursor: None,
            source: None,
            before: None,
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

    pub(crate) async fn open(
        client: Client,
        since: Option<Cursor>,
        before: Option<u64>,
        viewer: Option<Viewer>,
    ) -> Result<Self, SessionError> {
        let source = client
            .updates(since.as_ref(), before, viewer.as_ref())
            .await?;
        Ok(Self {
            cursor: since,
            source: Some(source),
            before,
            lost: false,
            ..Self::new(client, viewer)
        })
    }

    /// What the follower does meanwhile, from any task.
    pub fn handle(&self) -> FollowHandle {
        self.handle.in_session(self.client.session())
    }

    /// Follow the session of `client` from now on. It gets what was not sent
    /// yet.
    pub fn go_to(&mut self, client: Client) {
        self.asked.clear();
        self.client = client;
        self.cursor = None;
        self.source = None;
        self.before = None;
        self.starts_over = false;
        self.lost = true;
        self.over = false;
        self.awaits_start = false;
        self.missing = None;
        self.patience = HANDOVER;
    }

    /// Wait for the session, which someone else starts, however long that takes.
    pub fn await_start(&mut self) {
        self.awaits_start = true;
    }

    /// Get everything again, after an update that did not apply.
    pub fn start_over(&mut self) {
        self.cursor = None;
        self.before = None;
        if let Some(source) = &mut self.source {
            self.starts_over = true;
            source.say(Say::StartOver);
        }
    }

    /// Bring the entries `earlier` with an update, once they can be read. The page
    /// is empty if the transcript no longer has the one they come before.
    pub fn fetch_earlier(&mut self, earlier: Earlier) {
        self.before = Some(earlier.before);
        if let Some(source) = &mut self.source {
            source.say(Say::Earlier(earlier));
        }
    }

    fn take_order(&mut self, order: Order) {
        match order {
            Order::Act(mut asked) => {
                if let Some(source) = &mut self.source {
                    source.say(asked.say());
                    asked.said = true;
                }
                self.asked.push_back(asked);
            }
            Order::Forget(id) => {
                self.asked.retain(|asked| asked.id != id);
                if let Some(source) = &mut self.source {
                    source.say(Say::Forget { id });
                }
            }
            Order::Present(viewer) => {
                self.viewer = Some(viewer.clone());
                // A new connection says it by itself.
                if let Some(source) = &mut self.source {
                    source.say(Say::Act {
                        id: 0,
                        session: self.client.session().to_owned(),
                        action: Action::Present { viewer },
                        key: None,
                    });
                }
            }
            Order::Earlier(earlier) => self.fetch_earlier(earlier),
            Order::StartOver => self.start_over(),
        }
    }

    /// Asks what waits for a connection, and again what the last one left
    /// without an answer.
    fn ask_again(&mut self, source: &mut Stream) {
        self.asked.retain(|asked| !asked.said || asked.repeats());
        for asked in &mut self.asked {
            source.say(asked.say());
            asked.said = true;
        }
    }

    /// Returns when it is time to look again for a session that is yet to
    /// start. Cancel safe.
    async fn rest_until_start(&mut self) {
        let waited = self.missing.get_or_insert_with(Instant::now).elapsed();
        let rest = (waited / 10).clamp(START_SOONEST, START_LATEST);
        if let Ok(Some(order)) = timeout(rest, self.orders.recv()).await {
            self.take_order(order);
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
                    Some(order) = self.orders.recv() => {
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
                        let asked = self.asked.iter().position(|asked| asked.id == id);
                        if let Some(asked) = asked.and_then(|at| self.asked.remove(at)) {
                            let _ = asked.answers.send(Answered::Done(reply));
                        }
                        continue;
                    }
                    Next::Part { id, part } => {
                        if let Some(asked) = self.asked.iter().find(|asked| asked.id == id) {
                            let _ = asked.answers.send(Answered::Part(part));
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
            match self
                .client
                .updates(self.cursor.as_ref(), self.before, self.viewer.as_ref())
                .await
            {
                Ok(mut source) => {
                    self.ask_again(&mut source);
                    self.source = Some(source);
                    self.starts_over = false;
                    self.missing = None;
                }
                Err(error) => match (error, self.client.host().is_here()) {
                    (error @ SessionError::Control(ControlError::Outdated), _) => {
                        return Err(error)
                    }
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
        if let Some(moved) = update.moved {
            if self.viewer.is_some() && !moved.elsewhere {
                self.client = self.client.in_session(&moved.session);
                self.cursor = None;
                self.before = None;
                self.starts_over = false;
            } else {
                self.finish();
            }
            return Ok(Some(Followed::Moved(moved)));
        }
        if let Some(ended) = update.ended {
            self.source = None;
            self.lost = true;
            self.patience = RESTART;
            if !ended.restarts {
                self.finish();
            }
            return Ok(Some(Followed::Ended(ended)));
        }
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
        if update.reset || update.earlier.is_some() {
            self.before = None;
        }
        self.cursor = Some(update.cursor.clone());
        Ok(Some(Followed::Update(update)))
    }

    /// Nothing follows, and nobody answers any more.
    fn finish(&mut self) {
        self.over = true;
        self.source = None;
        self.asked.clear();
    }
}
