//! What the clients that follow a session receive.
//!
//! Nothing is sent until a client asks for what comes after its cursor, so a
//! slow one gets fewer, larger updates and the session keeps nothing for it.
use super::agent_transcripts::AgentTranscript;
use super::Session;
use protocol::feed::{
    AgentUpdate, Cursor, Ended, EntryChange, Event, Moved, Page, Returned, Update, Wanted,
};
use serde_json::{json, Value};
use smelt_control::wire::{Following, Watched};
use smelt_control::{Prompt, Queued};
use smelt_core::part::Part as _;
use smelt_session::document::PageRead;
use smelt_session::RecordLog;
use smelt_transcript::feed::PAGE_BYTES;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{oneshot, watch};

/// How much of the transcript a client that starts over gets at once. It
/// asks for others when it needs them.
const LATEST_BYTES: usize = 256 * 1024;
/// How much of the transcript of an agent a client that starts to watch it gets.
/// There are no pages of what comes before.
const AGENT_BYTES: usize = 4 * 1024 * 1024;
/// How many events are kept for a client that is behind.
const LATEST_EVENTS: usize = 64;

/// How much input that returns to its user waits for an update. Larger input
/// only comes with the answer, which may be too large without ending the
/// connection.
const RETURNED_BYTES: usize = 4 * 1024 * 1024;

/// What the followers of a session see.
#[derive(Default)]
pub struct Feed {
    opening: Opening,
    /// Advances with every change to a part.
    revision: u64,
    /// The small documents, by name.
    parts: BTreeMap<String, Part>,
    /// The last events, with the revision of each.
    events: VecDeque<(u64, Event)>,
    /// The transcripts of the agents that anybody watched, by their session.
    pub(super) agents: HashMap<String, AgentTranscript>,
    followers: Vec<(Follower, oneshot::Sender<Next>)>,
    /// Each connection that follows holds a receiver, also between updates.
    connections: watch::Sender<()>,
    /// Some follower has an update, as it asks for the next one.
    told: bool,
    /// The UIs that are present go on with this session.
    moved: Option<String>,
    ended: Option<Ended>,
}

/// Tells the cursors of a feed from those of an earlier one.
struct Opening(String);

impl Default for Opening {
    fn default() -> Self {
        let opening = crate::control::random().expect("the system gives random numbers");
        Self(format!("{:016x}", u64::from_be_bytes(opening)))
    }
}

struct Part {
    /// The revision that changed it last.
    revision: u64,
    /// What counts as a change to it, unless all of `value` does.
    identity: Option<Value>,
    value: Value,
}

/// What the session did for a connection.
#[derive(Clone, Default)]
pub(crate) struct Acts(Arc<Mutex<Acted>>);

#[derive(Default)]
struct Acted {
    /// The key of the last action.
    last: Option<String>,
    /// The input that went back to its user, until the connection has it.
    returned: Vec<Returning>,
}

struct Returning {
    revision: u64,
    bytes: usize,
    input: Returned,
}

impl Acts {
    fn lock(&self) -> MutexGuard<'_, Acted> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

pub(crate) struct Follower {
    pub at: Following,
    /// It is a UI, which goes where its user goes.
    pub shows: bool,
    /// Of its connection.
    pub acts: Acts,
    /// It takes an update even if nothing changed.
    pub at_once: bool,
}

/// An update that may still need entries from storage.
pub(crate) struct Next {
    update: Update,
    page: Option<PageRead>,
    /// The follower asked for the page.
    asked: bool,
}

impl From<Update> for Next {
    fn from(update: Update) -> Self {
        Self {
            update,
            page: None,
            asked: false,
        }
    }
}

impl Next {
    pub(crate) async fn finish(self) -> Update {
        let Self {
            mut update,
            page,
            asked,
        } = self;
        if let Some(read) = page {
            let page = tokio::task::spawn_blocking(read).await.ok().flatten();
            show_page(&mut update, page, asked);
        }
        update
    }

    /// The same for a caller that may wait for storage.
    #[cfg(feature = "harness")]
    pub(crate) fn finish_here(self) -> Update {
        let mut update = self.update;
        if let Some(read) = self.page {
            show_page(&mut update, read(), self.asked);
        }
        update
    }
}

/// Adds a page, or that the one which the follower asked for can't be read now.
fn show_page(update: &mut Update, page: Option<Page>, asked: bool) {
    update.unread = page.is_none() && asked;
    update.page = page.map(Box::new);
}

/// What a cursor names.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Position {
    parts: u64,
    /// The transcript, and its revision.
    epoch: u64,
    transcript: u64,
}

/// What `cursor`, which starts with `opening`, says after that.
fn fields<'a>(cursor: &'a Cursor, opening: &str) -> Option<std::str::Split<'a, char>> {
    let mut fields = cursor.0.split('.');
    (fields.next()? == opening).then_some(fields)
}

impl Feed {
    /// The feed once the session was read from the store. The followers start
    /// over, and what returns to them keeps its order.
    pub(crate) fn replaced(self) -> Self {
        Self {
            followers: self.followers,
            connections: self.connections,
            revision: self.revision,
            ..Self::default()
        }
    }

    /// Send the UIs on to `session`, which another process may run.
    pub(crate) fn send_to(&mut self, session: String) {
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

    pub(crate) fn has_ended(&self) -> bool {
        self.ended.is_some()
    }

    /// Held by a connection for as long as it follows.
    pub(crate) fn connect(&self) -> watch::Receiver<()> {
        self.connections.subscribe()
    }

    /// Whether any connection follows.
    pub(crate) fn is_followed(&self) -> bool {
        !self.connections.is_closed()
    }

    /// Waits until no connection follows any more. Cancel safe.
    pub async fn left(&self) {
        self.connections.closed().await;
    }

    /// What comes next for `follower`, once there is something.
    pub(crate) fn follow(&mut self, follower: Follower) -> oneshot::Receiver<Next> {
        let since = follower.at.since.as_ref();
        self.told |= since.is_some_and(|cursor| self.position(cursor).is_some());
        let (reply, update) = oneshot::channel();
        self.followers.push((follower, reply));
        update
    }

    /// The session did the action `key` of the connection that `acts` belongs to.
    /// Its followers hear of it even if nothing else changed.
    pub(crate) fn acted(&mut self, acts: &Acts, key: String) {
        acts.lock().last = Some(key);
        self.revision += 1;
    }

    /// The action `key` of the connection that `acts` belongs to gave `prompt`
    /// back to its user.
    pub(super) fn returned(&mut self, acts: &Acts, key: String, prompt: &Prompt) {
        let images = prompt.images.iter().map(|image| image.url.len());
        let bytes = prompt.text.len() + images.sum::<usize>();
        let returned = &mut acts.lock().returned;
        let waiting: usize = returned.iter().map(|returned| returned.bytes).sum();
        if waiting + bytes > RETURNED_BYTES {
            return;
        }
        self.revision += 1;
        let prompt = json!(prompt);
        returned.push(Returning {
            revision: self.revision,
            bytes,
            input: Returned { key, prompt },
        });
    }

    fn cursor(&self, at: Position) -> Cursor {
        let Position {
            parts,
            epoch,
            transcript,
        } = at;
        Cursor(format!("{}.{parts}.{epoch}.{transcript}", self.opening.0))
    }

    /// Where `cursor` points, unless another process made it.
    fn position(&self, cursor: &Cursor) -> Option<Position> {
        let mut fields = fields(cursor, &self.opening.0)?;
        let mut number = || fields.next()?.parse().ok();
        Some(Position {
            parts: number()?,
            epoch: number()?,
            transcript: number()?,
        })
    }

    fn refresh(&mut self, name: &str, value: Value) {
        self.refresh_as(name, None, value);
    }

    /// A part whose `value` also tells the time, which alone is no change. Its
    /// `identity` leaves that out.
    fn refresh_as(&mut self, name: &str, identity: Option<Value>, value: Value) {
        if let Some(known) = self.parts.get_mut(name) {
            let same = match &identity {
                Some(_) => known.identity == identity,
                None => known.value == value,
            };
            if same {
                known.value = value;
                return;
            }
        }
        self.revision += 1;
        let part = Part {
            revision: self.revision,
            identity,
            value,
        };
        self.parts.insert(name.to_owned(), part);
    }

    fn occurred(&mut self, events: Vec<Event>) {
        for event in events {
            self.revision += 1;
            self.events.push_back((self.revision, event));
        }
        let old = self.events.len().saturating_sub(LATEST_EVENTS);
        self.events.drain(..old);
    }

    /// What comes next in the transcript of an agent, if the session knows it.
    fn next_of_agent(&self, agent: &Watched) -> Option<AgentUpdate> {
        let transcript = self.agents.get(&agent.session)?.blocks();
        let now = transcript.change_revision();
        let since = agent.since.as_ref();
        let since = since.and_then(|cursor| fields(cursor, &self.opening.0)?.next()?.parse().ok());
        if since == Some(now) {
            return None;
        }
        let changes = since.and_then(|since| transcript.entry_changes(since));
        Some(AgentUpdate {
            session: agent.session.clone(),
            cursor: Cursor(format!("{}.{now}", self.opening.0)),
            reset: changes.is_none(),
            transcript: changes.unwrap_or_else(|| transcript.latest_entries(AGENT_BYTES)),
        })
    }

    /// Whether a follower waits for an update. After the end, it hears of that
    /// instead.
    fn is_awaited(&mut self) -> bool {
        self.followers.retain(|(_, reply)| !reply.is_closed());
        if self.followers.is_empty() {
            return false;
        }
        let Some(ended) = &self.ended else {
            return true;
        };
        self.told = true;
        for (_, reply) in self.followers.drain(..) {
            let last = Update {
                ended: Some(ended.clone()),
                ..Update::default()
            };
            let _ = reply.send(last.into());
        }
        false
    }

    /// The sessions of the agents that somebody watches.
    fn watched_agents(&self) -> BTreeSet<String> {
        let followers = self.followers.iter();
        let watched = followers.filter_map(|(follower, _)| follower.at.agent.as_ref());
        watched.map(|agent| agent.session.clone()).collect()
    }

    fn answer(&mut self, records: &impl RecordLog) {
        for (follower, reply) in std::mem::take(&mut self.followers) {
            let moved = self.moved.clone().filter(|_| follower.shows);
            let next = match moved {
                Some(session) => Some(Next::from(Update {
                    moved: Some(Moved { session }),
                    ..Update::default()
                })),
                None => self.next(&follower, records),
            };
            match next {
                Some(next) => drop(reply.send(next)),
                None => self.followers.push((follower, reply)),
            }
        }
    }

    fn next(&self, follower: &Follower, records: &impl RecordLog) -> Option<Next> {
        let now = Position {
            parts: self.revision,
            epoch: records.epoch(),
            transcript: records.feed_revision(),
        };
        let Following {
            since,
            wanted,
            agent,
        } = &follower.at;
        let since = since.as_ref();
        let since = since.and_then(|cursor| self.position(cursor));
        let agent = agent.as_ref().and_then(|agent| self.next_of_agent(agent));
        let changed = since != Some(now) || wanted.is_some() || agent.is_some();
        if !changed && !follower.at_once {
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
        // Nobody heard yet what happened before the first follower came. Another
        // new one knows how everything is now.
        let first = (!self.told).then_some(0);
        let heard = since.map_or(first, |since| Some(since.parts));
        let asked = wanted.filter(|wanted| !reset || wanted.outlasts_reset());
        let (wanted, bytes) = match asked {
            Some(_) => (asked, PAGE_BYTES),
            // One that starts over learns which message comes before its first
            // entry.
            None => {
                let changes = transcript.as_ref().filter(|_| reset);
                let first = changes.and_then(|transcript| transcript.changes.first());
                let first = first.and_then(|first| match first {
                    EntryChange::Insert { entry, .. } => Some(Wanted::Before(entry.id)),
                    _ => None,
                });
                (first, 0)
            }
        };
        let mut acts = follower.acts.lock();
        // It has what came before its cursor.
        if let Some(since) = since {
            acts.returned
                .retain(|returned| returned.revision > since.parts);
        }
        let returned = acts.returned.iter();
        let parts = self.parts.iter();
        let update = Update {
            cursor: self.cursor(now),
            reset,
            acted: acts.last.clone(),
            returned: returned.map(|returned| returned.input.clone()).collect(),
            moved: None,
            ended: None,
            parts: parts
                .filter(|(_, part)| part.revision > seen)
                .map(|(name, part)| (name.clone(), part.value.clone()))
                .collect(),
            events: self
                .events
                .iter()
                .filter(|(revision, _)| heard.is_some_and(|heard| *revision > heard))
                .map(|(_, event)| event.clone())
                .collect(),
            transcript,
            page: None,
            unread: false,
            agent,
        };
        Some(Next {
            update,
            page: wanted.map(|wanted| records.page(wanted, bytes)),
            asked: asked.is_some(),
        })
    }
}

impl Session {
    /// Answer every follower that is behind. The main loop calls it before it
    /// waits, and pays for it only while someone follows.
    pub(crate) fn publish_feed(&mut self) {
        let clients = &mut self.clients;
        if clients.viewers.is_empty() {
            clients.feed.moved = None;
        }
        if !clients.feed.is_awaited() {
            return;
        }
        let _perf = smelt_perf::perf::begin("session:publish_feed");
        for session in clients.feed.watched_agents() {
            self.refresh_agent_transcript(session);
        }
        let work = self.work();
        let mut parts = vec![
            ("status", json!(self.snapshot())),
            ("info", json!(self.info())),
            ("turn", json!(self.engine_state())),
            ("requests", json!(self.asks())),
            ("queue", json!(self.queued())),
            ("commands", json!(self.session_commands())),
        ];
        let state = self.with_lua(|lua| lua.session_state());
        let signals = &mut self.core.signals;
        parts.push(("signals", json!(signals.session_states(&self.lua.lua))));
        let events = signals.take_session_events(&self.lua.lua);

        let feed = &mut self.clients.feed;
        for (name, value) in parts {
            feed.refresh(name, value);
        }
        for (path, value) in state {
            feed.refresh(&path, value);
        }
        feed.refresh_as("work", Some(json!(work.timeless())), json!(work));
        feed.occurred(events);
        feed.answer(self.conversation.records());
    }

    fn queued(&self) -> Vec<Queued> {
        let queued = self.queue().pending().map(|(stage, input)| Queued {
            stage: stage.as_str().to_owned(),
            text: input.display(),
            sent_at_ms: input.sent_at_ms(),
        });
        queued.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smelt_session::document::NoRecords;

    fn follower(since: Option<&Update>, acts: Acts) -> Follower {
        Follower {
            at: Following {
                since: since.map(|update| update.cursor.clone()),
                ..Following::default()
            },
            shows: true,
            acts,
            at_once: false,
        }
    }

    #[test]
    fn an_action_that_changes_nothing_brings_an_update_to_its_connection_or_the_next() {
        let mut feed = Feed::default();
        let next = |feed: &Feed, since, last: &Acts| {
            let next = feed.next(&follower(since, last.clone()), &NoRecords::default());
            next.map(|next| next.update)
        };
        let connection = Acts::default();
        let first = next(&feed, None, &connection).unwrap();
        assert!(next(&feed, Some(&first), &connection).is_none());

        feed.acted(&connection, "key".into());
        let second = next(&feed, Some(&first), &connection).unwrap();
        assert!(!second.reset);
        assert_eq!(second.acted.as_deref(), Some("key"));
        assert!(next(&feed, Some(&second), &connection).is_none());

        let after_loss = next(&feed, Some(&first), &Acts::default()).unwrap();
        assert!(!after_loss.reset);
        assert_eq!(after_loss.acted, None);
    }

    #[test]
    fn returned_input_comes_until_its_connection_asks_for_what_follows_it() {
        let mut feed = Feed::default();
        let next = |feed: &Feed, since, acts: &Acts| {
            let next = feed.next(&follower(since, acts.clone()), &NoRecords::default());
            next.map(|next| next.update)
        };
        let connection = Acts::default();
        let first = next(&feed, None, &connection).unwrap();
        feed.returned(&connection, "key".into(), &"text".to_owned().into());
        // The first of these did not reach the connection.
        next(&feed, Some(&first), &connection).unwrap();
        let second = next(&feed, Some(&first), &connection).unwrap();
        let returned = Returned {
            key: "key".into(),
            prompt: json!({"text": "text"}),
        };
        assert_eq!(second.returned, [returned]);
        assert!(next(&feed, Some(&second), &connection).is_none());

        let another = next(&feed, Some(&first), &Acts::default()).unwrap();
        assert!(another.returned.is_empty());

        let large = "a".repeat(RETURNED_BYTES + 1);
        feed.returned(&connection, "large".into(), &large.into());
        assert!(next(&feed, Some(&second), &connection).is_none());
    }

    #[test]
    fn a_follower_that_starts_over_hears_the_events_it_missed() {
        let mut feed = Feed {
            told: true,
            ..Feed::default()
        };
        let occur = |feed: &mut Feed, name: &str| {
            let (name, payload) = (name.to_owned(), Value::Null);
            feed.occurred(vec![Event { name, payload }]);
        };
        occur(&mut feed, "heard");
        let mut known = follower(None, Acts::default());
        known.at.since = Some(feed.cursor(Position {
            parts: feed.revision,
            epoch: NoRecords::default().epoch() + 1,
            transcript: 0,
        }));
        occur(&mut feed, "missed");

        let events = |follower| {
            let next = feed.next(&follower, &NoRecords::default()).unwrap();
            assert!(next.update.reset);
            let events = next.update.events.into_iter();
            events.map(|event| event.name).collect::<Vec<_>>()
        };
        assert_eq!(events(known), ["missed"]);
        assert!(events(follower(None, Acts::default())).is_empty());
    }

    #[test]
    fn early_events_come_with_each_update_until_a_follower_has_one() {
        let mut feed = Feed::default();
        feed.occurred(vec![Event {
            name: "early".into(),
            payload: Value::Null,
        }]);
        let follow = |feed: &mut Feed, since: Option<&Update>| {
            let follower = Follower {
                at_once: true,
                ..follower(since, Acts::default())
            };
            let mut next = feed.follow(follower);
            feed.answer(&NoRecords::default());
            next.try_recv().unwrap().update
        };
        // Its connection asks again before it sent the first one.
        assert_eq!(follow(&mut feed, None).events.len(), 1);
        let first = follow(&mut feed, None);
        assert_eq!(first.events.len(), 1);

        assert!(follow(&mut feed, Some(&first)).events.is_empty());
        assert!(follow(&mut feed, None).events.is_empty());
    }

    #[test]
    fn a_follower_that_waits_starts_over_once_when_the_session_is_read_again() {
        let mut feed = Feed::default();
        let mut waits = feed.follow(follower(None, Acts::default()));
        let mut feed = feed.replaced();
        feed.answer(&NoRecords::default());
        let first = waits.try_recv().unwrap().update;
        assert!(first.reset);

        let again = follower(Some(&first), Acts::default());
        assert!(feed.next(&again, &NoRecords::default()).is_none());
    }
}
