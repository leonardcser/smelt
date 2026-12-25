//! What the clients that follow a session receive.
//!
//! Nothing is sent until a client asks for what comes after its cursor, so a
//! slow one gets fewer, larger updates and the session keeps nothing for it.
use super::schedule::SessionInput;
use super::{inspect, SessionFrontend};
use protocol::feed::{Cursor, Earlier, Ended, EntryChange, Event, Moved, Update};
use serde_json::{json, Value};
use smelt_control::Queued;
use smelt_session::document::EarlierRead;
use smelt_session::RecordLog;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{oneshot, watch};

/// How much of the transcript a client that starts over gets at once. It
/// reads earlier entries when it needs them.
const LATEST_BYTES: usize = 256 * 1024;
/// How much a page of earlier entries holds.
const PAGE_BYTES: usize = 256 * 1024;
/// How much a page holds that reaches back to an entry the client asked for.
/// It fits in one frame.
const REACH_BYTES: usize = 4 * 1024 * 1024;
/// How many events are kept for a client that is behind.
const LATEST_EVENTS: usize = 64;

/// One opening of a conversation, as its followers see it.
#[derive(Default)]
pub struct Feed {
    /// Tells cursors of this opening from any other. Empty until someone
    /// follows.
    opening: String,
    /// Advances with every change to a part.
    revision: u64,
    /// The small documents, by name.
    parts: BTreeMap<&'static str, Part>,
    /// The last events, with the revision of each.
    events: VecDeque<(u64, Event)>,
    followers: Vec<(Follower, oneshot::Sender<Next>)>,
    /// Each connection that follows holds a receiver, also between updates.
    connections: watch::Sender<()>,
    /// Some follower got an update of this opening.
    told: bool,
    /// The UIs that are present go on with this session.
    moved: Option<String>,
    ended: Option<Ended>,
}

struct Part {
    /// The revision that changed it last.
    revision: u64,
    /// What counts as a change to it.
    identity: Value,
    value: Value,
}

/// The key of the last action that the session did for a connection.
#[derive(Clone, Default)]
pub(crate) struct LastAction(Arc<Mutex<Option<String>>>);

impl LastAction {
    fn key(&self) -> MutexGuard<'_, Option<String>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

pub(crate) struct Follower {
    pub session: String,
    pub since: Option<Cursor>,
    pub earlier: Option<Earlier>,
    /// It is a UI, which goes where its user goes.
    pub shows: bool,
    /// Of its connection.
    pub last_action: LastAction,
}

/// An update that may still need entries from storage.
pub(crate) struct Next {
    update: Update,
    earlier: Option<EarlierRead>,
}

impl From<Update> for Next {
    fn from(update: Update) -> Self {
        Self {
            update,
            earlier: None,
        }
    }
}

impl Next {
    pub(crate) async fn finish(self) -> Update {
        let Self {
            mut update,
            earlier,
        } = self;
        if let Some(read) = earlier {
            let page = tokio::task::spawn_blocking(read).await.ok().flatten();
            update.earlier = page.map(Box::new);
        }
        update
    }
}

/// What a cursor names.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Position {
    parts: u64,
    /// The transcript, and its revision.
    epoch: u64,
    transcript: u64,
}

impl Feed {
    /// The feed of the conversation that replaces this one. The followers learn
    /// from it where they are.
    pub(crate) fn replaced(self) -> Self {
        Self {
            followers: self.followers,
            connections: self.connections,
            ..Self::default()
        }
    }

    /// Send the UIs on to `session`, which another process may run.
    pub fn send_to(&mut self, session: String) {
        self.moved = Some(session);
    }

    /// Whether the UIs that are present go on with another process.
    pub(crate) fn sends_on(&self) -> bool {
        self.moved.is_some()
    }

    /// Whether anyone followed the session yet.
    pub fn told(&self) -> bool {
        self.told
    }

    /// The process ends, which every follower hears last.
    pub fn end(&mut self, ended: Ended) {
        self.ended = Some(ended);
    }

    /// Held by a connection for as long as it follows.
    pub(crate) fn connect(&self) -> watch::Receiver<()> {
        self.connections.subscribe()
    }

    /// Whether any connection follows.
    pub fn is_followed(&self) -> bool {
        !self.connections.is_closed()
    }

    /// Waits until no connection follows any more. Cancel safe.
    pub async fn left(&self) {
        self.connections.closed().await;
    }

    /// What comes next for `follower`, once there is something.
    pub(crate) fn follow(&mut self, follower: Follower) -> Result<oneshot::Receiver<Next>, String> {
        if self.opening.is_empty() {
            let opening = u64::from_be_bytes(crate::control::random()?);
            self.opening = format!("{opening:016x}");
        }
        let (reply, update) = oneshot::channel();
        self.followers.push((follower, reply));
        Ok(update)
    }

    /// The session did the action `key` of the connection that `last` belongs to.
    /// Its followers hear of it even if nothing else changed.
    pub(crate) fn acted(&mut self, last: &LastAction, key: String) {
        *last.key() = Some(key);
        self.revision += 1;
    }

    fn cursor(&self, at: Position) -> Cursor {
        let Position {
            parts,
            epoch,
            transcript,
        } = at;
        Cursor(format!("{}.{parts}.{epoch}.{transcript}", self.opening))
    }

    /// Where `cursor` points, unless another opening made it.
    fn position(&self, cursor: &Cursor) -> Option<Position> {
        let mut fields = cursor.0.split('.');
        if fields.next()? != self.opening {
            return None;
        }
        let mut number = || fields.next()?.parse().ok();
        Some(Position {
            parts: number()?,
            epoch: number()?,
            transcript: number()?,
        })
    }

    fn refresh(&mut self, name: &'static str, value: Value) {
        self.refresh_as(name, value.clone(), value);
    }

    /// A part whose `value` also tells the time, which alone is no change.
    fn refresh_as(&mut self, name: &'static str, identity: Value, value: Value) {
        let known = self.parts.get(name);
        let known = known.filter(|part| part.identity == identity);
        let revision = known.map_or(self.revision + 1, |part| part.revision);
        self.revision = self.revision.max(revision);
        self.parts.insert(
            name,
            Part {
                revision,
                identity,
                value,
            },
        );
    }

    fn occurred(&mut self, events: Vec<Event>) {
        for event in events {
            self.revision += 1;
            self.events.push_back((self.revision, event));
        }
        let old = self.events.len().saturating_sub(LATEST_EVENTS);
        self.events.drain(..old);
    }

    fn next(&self, follower: &Follower, records: &impl RecordLog) -> Option<Next> {
        let now = Position {
            parts: self.revision,
            epoch: records.epoch(),
            transcript: records.feed_revision(),
        };
        let since = follower.since.as_ref();
        let since = since.and_then(|cursor| self.position(cursor));
        if since == Some(now) && follower.earlier.is_none() {
            return None;
        }
        let changes = since
            .filter(|since| since.epoch == now.epoch)
            .and_then(|since| Some((since, records.entry_changes(since.transcript)?)));
        let reset = changes.is_none();
        let (seen, transcript) = match changes {
            Some((since, changes)) => {
                let changed = since.transcript != now.transcript;
                (since.parts, changed.then_some(changes))
            }
            None => (0, Some(records.latest_entries(LATEST_BYTES))),
        };
        let (wanted, bytes) = match follower.earlier.filter(|_| !reset) {
            Some(wanted) if wanted.through.is_some() => (Some(wanted), REACH_BYTES),
            Some(wanted) => (Some(wanted), PAGE_BYTES),
            // One that starts over no longer has the entry it asked about. It
            // only learns which message comes before its first one.
            None => {
                let changes = transcript.as_ref().filter(|_| reset);
                let first = changes.and_then(|transcript| transcript.changes.first());
                let first = first.and_then(|first| match first {
                    EntryChange::Insert { entry, .. } => Some(Earlier::before(entry.id)),
                    _ => None,
                });
                (first, 0)
            }
        };
        let parts = self.parts.iter();
        let update = Update {
            cursor: self.cursor(now),
            reset,
            changed: follower.last_action.key().clone(),
            moved: None,
            ended: None,
            parts: parts
                .filter(|(_, part)| part.revision > seen)
                .map(|(name, part)| ((*name).to_owned(), part.value.clone()))
                .collect(),
            // One that starts over knows how everything is now, but nobody heard
            // yet what happened before the first one came.
            events: self
                .events
                .iter()
                .filter(|(revision, _)| (!reset || !self.told) && *revision > seen)
                .map(|(_, event)| event.clone())
                .collect(),
            transcript,
            earlier: None,
        };
        Some(Next {
            update,
            earlier: wanted.map(|wanted| records.earlier_entries(wanted, bytes)),
        })
    }
}

/// Answer every follower that is behind. A loop calls it before it waits, and
/// pays for it only while someone follows.
pub fn publish(owner: &mut impl SessionFrontend) {
    let runtime = owner.runtime_mut();
    let feed = &mut runtime.feed;
    feed.followers.retain(|(_, reply)| !reply.is_closed());
    if runtime.viewers.is_empty() {
        feed.moved = None;
    }
    if feed.followers.is_empty() {
        return;
    }
    if let Some(ended) = &feed.ended {
        feed.told = true;
        for (_, reply) in feed.followers.drain(..) {
            let ended = Some(ended.clone());
            let last = Update {
                ended,
                ..Update::default()
            };
            let _ = reply.send(last.into());
        }
        return;
    }
    let session = owner.session_id();
    let status = json!(inspect::snapshot(owner));
    let info = json!(inspect::info(owner));
    let work = owner.work();
    let turn = json!(owner.engine_state());
    let requests = json!(super::act::asks(owner).unwrap_or_default());
    let commands = json!(inspect::session_commands(owner));
    let lua = owner.lua();
    let signals = &mut owner.core().signals;
    let states = json!(signals.session_states(&lua.lua));
    let events = signals.take_session_events(&lua.lua);
    let runtime = owner.runtime_mut();
    let queue = runtime.queue.pending().map(|(stage, input)| Queued {
        stage: stage.as_str().to_owned(),
        text: input.text(),
        sent_at_ms: input.sent_at_ms(),
    });
    let queue = json!(queue.collect::<Vec<_>>());
    let feed = &mut runtime.feed;
    feed.refresh("status", status);
    feed.refresh("info", info);
    feed.refresh_as("work", json!(work.timeless()), json!(work));
    feed.refresh("turn", turn);
    feed.refresh("requests", requests);
    feed.refresh("queue", queue);
    feed.refresh("signals", states);
    feed.refresh("commands", commands);
    feed.occurred(events);
    let records = runtime.open.document().records();
    for (follower, reply) in std::mem::take(&mut feed.followers) {
        let sent = feed.moved.as_ref().filter(|_| follower.shows);
        let elsewhere = sent.is_some();
        let left = follower.session != session;
        let next = match sent.or(left.then_some(&session)).cloned() {
            Some(session) => {
                let moved = Some(Moved { session, elsewhere });
                Some(Next::from(Update {
                    moved,
                    ..Update::default()
                }))
            }
            None => feed.next(&follower, records),
        };
        match next {
            Some(next) => {
                feed.told = true;
                drop(reply.send(next));
            }
            None => feed.followers.push((follower, reply)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_session::document::NoRecords;

    fn follower(since: Option<&Update>, last_action: LastAction) -> Follower {
        Follower {
            session: String::new(),
            since: since.map(|update| update.cursor.clone()),
            earlier: None,
            shows: true,
            last_action,
        }
    }

    #[test]
    fn an_action_that_changes_nothing_brings_an_update_to_its_connection_or_the_next() {
        let mut feed = Feed::default();
        let next = |feed: &Feed, since, last: &LastAction| {
            let next = feed.next(&follower(since, last.clone()), &NoRecords::default());
            next.map(|next| next.update)
        };
        let connection = LastAction::default();
        let first = next(&feed, None, &connection).unwrap();
        assert!(next(&feed, Some(&first), &connection).is_none());

        feed.acted(&connection, "key".into());
        let second = next(&feed, Some(&first), &connection).unwrap();
        assert!(!second.reset);
        assert_eq!(second.changed.as_deref(), Some("key"));
        assert!(next(&feed, Some(&second), &connection).is_none());

        let after_loss = next(&feed, Some(&first), &LastAction::default()).unwrap();
        assert!(!after_loss.reset);
        assert_eq!(after_loss.changed, None);
    }
}
