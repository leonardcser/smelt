//! What a session tells the clients that follow it.
//!
//! There is one message, an [`Update`]. A snapshot is an update that starts
//! from nothing. [`Mirror`] applies updates, so a client of any kind ends with
//! what the session holds.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// The kind of the entries that hold what the user said.
pub const PROMPT_KIND: &str = "user";

/// Names what a client has seen. Only the session that made it can read it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub String);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Update {
    /// What the client has seen once it applied this.
    pub cursor: Cursor,
    /// Forget everything before applying this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
    /// The key of the last action that came on this connection and that the
    /// update shows. It shows the ones before that too, and none that came
    /// later. Every action with a key that the session did brings an update,
    /// also if nothing else changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acted: Option<String>,
    /// Input that the session no longer shows because it goes back to the user,
    /// oldest first. The answer to the action has it too, and is the only one to
    /// have it if it is large.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returned: Vec<Returned>,
    /// The session that the UIs of this one show next. It is the last update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<Moved>,
    /// The process of the session ends. Only a session that restarts goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
    /// Small documents by name, whole, for each that changed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parts: BTreeMap<String, Value>,
    /// What happened since the last update, oldest first, such as `turn_end`.
    /// An update that starts from nothing only has what happened before
    /// anyone followed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<Event>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<TranscriptUpdate>,
    /// The entries that the client asked for, once they can be read. An update
    /// that starts from nothing has a page without entries, for the
    /// [`Entries::prompt`] above the ones it brings. It may lack that when it
    /// can't be read, and then the client has to ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<Box<Page>>,
    /// The entries that the client asked for can't be read now. The session
    /// tries again, and they come with a later update.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// What changed in the transcript of the agent that the client watches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentUpdate>,
}

/// Input that goes back to the user who asked for that.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Returned {
    /// Of the action that returned it.
    pub key: String,
    pub prompt: Value,
}

/// The transcript of an agent that works for the session. It has a cursor of
/// its own, so a client can start to watch one at any time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentUpdate {
    /// The session of the agent.
    pub session: String,
    /// What the client has seen of it once it applied this.
    pub cursor: Cursor,
    /// Forget the transcript before applying this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
    pub transcript: TranscriptUpdate,
}

impl From<AgentUpdate> for Update {
    /// The update as a client gets it that follows the agent alone.
    fn from(agent: AgentUpdate) -> Self {
        Self {
            cursor: agent.cursor,
            reset: agent.reset,
            transcript: Some(agent.transcript),
            ..Self::default()
        }
    }
}

/// The session that takes the place of another in front of its user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moved {
    /// It may not run yet.
    pub session: String,
}

/// How the process of a session ended.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    /// Another process takes over. Following again finds it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restarts: bool,
    /// The exit status for a UI that ends with it.
    #[serde(default)]
    pub code: i32,
    /// What its user should read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Who ended the session, unless it restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<crate::session::Ending>,
}

/// Something that happened in the session. It changes nothing by itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub name: String,
    #[serde(default)]
    pub payload: Value,
}

/// Which entries a client wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wanted {
    /// The ones right before the entry with this ID.
    Before(u64),
    /// The ones right after it.
    After(u64),
    /// The ones around a place, instead of all that the client has.
    At(Place),
}

impl Wanted {
    /// Whether a client still wants it after it had to start over, and lost the
    /// entries it had.
    pub fn outlasts_reset(&self) -> bool {
        matches!(self, Self::At(_))
    }
}

/// Somewhere in the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    Start,
    End,
    /// The entry with this ID.
    Entry(u64),
    /// Behind this many saved entries.
    Record(u64),
}

/// A search for the next entry that shows some text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Find {
    /// As it shows in one line.
    pub text: String,
    /// The search starts next to this entry and goes on around the end of the
    /// transcript.
    pub from: u64,
    /// It starts with that entry instead.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub included: bool,
    /// The last entry that it looks at. The same as `from` makes it go through
    /// all of them.
    pub until: u64,
    /// It goes toward the start of the transcript.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub backward: bool,
}

/// What a [`Find`] came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// It may not show the text after all, which depends on the client. The
    /// search then goes on from there.
    pub entry: Option<u64>,
}

/// The answer to a client that asked for entries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    /// What the client asked for.
    pub wanted: Wanted,
    /// `None` when the transcript no longer has the entry that the client named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found: Option<Entries>,
}

/// Entries that follow each other.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entries {
    /// Oldest first.
    pub entries: Vec<Entry>,
    /// Saved entries before these.
    pub first: u64,
    /// The transcript ends with these.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end: bool,
    /// The last message of the user that comes before all of these. Entries that
    /// come `after` one do not tell it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
}

/// A message of the user, for a client that does not have its entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    /// The ID of its entry.
    pub id: u64,
    /// The start of its first line that is not blank.
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptUpdate {
    /// Saved entries of the whole transcript, including the ones that no
    /// update carried.
    pub records: u64,
    pub changes: Vec<EntryChange>,
}

/// One entry of the transcript.
///
/// A client may know only the end of a transcript. Changes to entries that it
/// does not know are about earlier ones, and it ignores them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Never changes, and never names another entry.
    pub id: u64,
    /// What the entry is, such as `user`, `assistant` or `tool`.
    pub kind: String,
    /// More text may follow.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streaming: bool,
    /// Whether the entry counts as a record of the saved transcript. Drafts,
    /// previews and input that waits do not.
    pub saved: bool,
    /// The entry is a note that waits to join the model's history. It stays
    /// behind every other one until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
    /// The item of the model's history that the entry shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<u64>,
    /// The contents, as the transcript is saved.
    pub block: Value,
    /// The status and output of a tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EntryChange {
    Remove {
        id: u64,
    },
    /// Adds an entry behind `after`, or before every other one.
    Insert {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
        entry: Entry,
    },
    /// Replaces an entry in place.
    Put {
        entry: Entry,
    },
    /// Adds `text` to the string at the JSON pointer `path` of an entry, which
    /// is `at` bytes long.
    Append {
        id: u64,
        path: String,
        at: u64,
        text: String,
    },
    /// Whether more text may follow, when nothing else changed.
    Streaming {
        id: u64,
        streaming: bool,
    },
}

/// An update does not follow what the client holds. Following again without a
/// cursor starts over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desync(String);

impl Desync {
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

impl std::fmt::Display for Desync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the update does not follow what is known: {}", self.0)
    }
}

impl std::error::Error for Desync {}

/// Where the entries that a client has sit in the transcript. They follow each
/// other, and at first they are the latest ones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extent {
    /// Saved entries of the whole transcript.
    records: u64,
    /// Saved entries before the known ones.
    first: u64,
    /// The transcript ends with the known entries.
    end: bool,
    /// The last message of the user before the known entries.
    prompt: Option<Prompt>,
    /// Whether the session told `prompt`, or that there is none.
    prompt_known: bool,
}

/// The entries that a client has, as far as an [`Extent`] needs to know them.
#[derive(Clone, Copy, Debug)]
pub struct Held {
    /// The IDs of the first entry and the last one.
    pub ends: Option<(u64, u64)>,
    /// How many of them are saved.
    pub records: u64,
}

/// Where the entries of a page go among the ones that a client has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// Before them.
    Front,
    /// After them.
    Back,
    /// In place of them.
    Replace,
}

impl Extent {
    /// That of a client which starts over and has no entries yet.
    pub fn start() -> Self {
        Self {
            end: true,
            ..Self::default()
        }
    }

    pub fn records(&self) -> u64 {
        self.records
    }

    pub fn earlier(&self) -> u64 {
        self.first
    }

    pub fn has_end(&self) -> bool {
        self.end
    }

    /// Whether the client has the whole transcript.
    pub fn is_whole(&self) -> bool {
        self.first == 0 && self.end
    }

    pub fn prompt(&self) -> Option<&Prompt> {
        self.prompt.as_ref()
    }

    pub fn prompt_known(&self) -> bool {
        self.prompt_known
    }

    /// The transcript has `records` saved entries now, and the client `held` of
    /// them.
    pub fn count(&mut self, records: u64, held: u64) {
        self.records = records;
        let others = records.saturating_sub(held);
        // While entries after the known ones are missing too, changes to others
        // do not tell their place. They are most likely at the end, and the next
        // page tells.
        self.first = match self.end {
            true => others,
            false => self.first.min(others),
        };
    }

    /// Whether `entry` goes among the known ones, behind the entry `after`, which
    /// the client may have, or before every other one.
    pub fn takes(
        &mut self,
        after: Option<u64>,
        has: impl Fn(u64) -> bool,
        is_empty: bool,
        entry: &Entry,
    ) -> Result<bool, Desync> {
        if after.map_or(self.first == 0, has) {
            return Ok(true);
        }
        if is_empty || self.is_whole() {
            let id = entry.id;
            return Err(Desync::new(format!("entry {id} follows an unknown one")));
        }
        if self.end && entry.kind == PROMPT_KIND {
            // It comes before the known entries.
            self.prompt_known = false;
        }
        Ok(false)
    }

    /// The transcript no longer has the entry `id`.
    pub fn removed(&mut self, id: u64) {
        let removed = self.prompt.take_if(|prompt| prompt.id == id);
        self.prompt_known &= removed.is_none();
    }

    /// Where the entries of `page` go. `None` if they no longer fit the ones that
    /// the client has, which stay.
    pub fn show(&mut self, page: &Page, held: Held) -> Result<Option<Join>, Desync> {
        let (first, last) = held.ends.unzip();
        let (join, known_before) = match page.wanted {
            Wanted::Before(before) if first == Some(before) => (Join::Front, 0),
            Wanted::After(after) if !self.end && last == Some(after) => (Join::Back, held.records),
            Wanted::At(_) if page.found.is_some() => (Join::Replace, 0),
            _ => return Ok(None),
        };
        let Some(found) = &page.found else {
            return Err(Desync::new("the session lacks a known entry"));
        };
        self.first = found.first.saturating_sub(known_before);
        if join != Join::Front {
            self.end = found.end;
        }
        if join != Join::Back {
            self.prompt.clone_from(&found.prompt);
            self.prompt_known = true;
        }
        Ok(Some(join))
    }

    /// The client forgets `records` saved entries at the front, of which the last
    /// message of the user is `prompt`.
    pub fn forget_front(&mut self, records: u64, prompt: Option<Prompt>) {
        self.first += records;
        if prompt.is_some() {
            self.prompt = prompt;
            self.prompt_known = true;
        }
    }

    /// The client forgets entries at the back.
    pub fn forget_back(&mut self) {
        self.end = false;
    }
}

/// What a client knows of a session, with the part of the transcript that it
/// asked for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mirror {
    cursor: Option<Cursor>,
    parts: BTreeMap<String, Value>,
    extent: Extent,
    entries: Vec<Entry>,
}

impl Mirror {
    /// Where to follow from after a lost connection.
    pub fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    pub fn part(&self, name: &str) -> Option<&Value> {
        self.parts.get(name)
    }

    /// The known entries, oldest first.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The last message of the user before the first known entry, if the session
    /// told it. A page of earlier entries does.
    pub fn prompt(&self) -> Option<&Prompt> {
        self.extent.prompt()
    }

    /// Saved entries before the first known one.
    pub fn earlier(&self) -> u64 {
        self.extent.earlier()
    }

    /// The entry to ask about for what comes before the known ones. `None` when
    /// all are known.
    pub fn earliest(&self) -> Option<u64> {
        let first = self.entries.first()?;
        (self.extent.earlier() > 0).then_some(first.id)
    }

    /// The entry to ask about for what comes after the known ones. `None` when the
    /// transcript ends with them.
    pub fn latest(&self) -> Option<u64> {
        let last = self.entries.last()?;
        (!self.extent.has_end()).then_some(last.id)
    }

    /// After an error the mirror knows nothing, so the next follow starts over.
    pub fn apply(&mut self, update: Update) -> Result<(), Desync> {
        let applied = self.try_apply(update);
        if applied.is_err() {
            *self = Self::default();
        }
        applied
    }

    fn try_apply(&mut self, update: Update) -> Result<(), Desync> {
        if update.reset {
            *self = Self {
                extent: Extent::start(),
                ..Self::default()
            };
        } else if self.cursor.is_none() {
            return Err(Desync::new("nothing is known yet"));
        }
        self.parts.extend(update.parts);
        if let Some(transcript) = update.transcript {
            let whole = self.extent.is_whole();
            for change in transcript.changes {
                self.change(change)?;
            }
            self.extent.count(transcript.records, self.known_records());
            if self.entries.is_empty() && !whole {
                return Err(Desync::new("no known entry is left"));
            }
        }
        if let Some(page) = update.page {
            self.show_page(*page)?;
        }
        self.cursor = Some(update.cursor);
        Ok(())
    }

    fn known_records(&self) -> u64 {
        self.entries.iter().filter(|entry| entry.saved).count() as u64
    }

    fn show_page(&mut self, page: Page) -> Result<(), Desync> {
        let ends = self.entries.first().zip(self.entries.last());
        let held = Held {
            ends: ends.map(|(first, last)| (first.id, last.id)),
            records: self.known_records(),
        };
        let Some((join, found)) = self.extent.show(&page, held)?.zip(page.found) else {
            return Ok(());
        };
        match join {
            Join::Front => drop(self.entries.splice(..0, found.entries)),
            Join::Back => self.entries.extend(found.entries),
            Join::Replace => self.entries = found.entries,
        }
        Ok(())
    }

    fn change(&mut self, change: EntryChange) -> Result<(), Desync> {
        match change {
            EntryChange::Remove { id } => {
                self.extent.removed(id);
                if let Some(index) = self.position(id) {
                    self.entries.remove(index);
                }
            }
            EntryChange::Insert { after, entry } => {
                if self.position(entry.id).is_some() {
                    return Err(Desync::new(format!("entry {} is already there", entry.id)));
                }
                let behind = after.and_then(|id| self.position(id));
                let is_empty = self.entries.is_empty();
                let has = |_| behind.is_some();
                if self.extent.takes(after, has, is_empty, &entry)? {
                    let index = behind.map_or(0, |index| index + 1);
                    self.entries.insert(index, entry);
                }
            }
            EntryChange::Put { entry } => {
                if let Some(index) = self.position(entry.id) {
                    self.entries[index] = entry;
                }
            }
            EntryChange::Append { id, path, at, text } => {
                if let Some(index) = self.position(id) {
                    let field = self.entries[index].field_mut(&path);
                    field
                        .filter(|field| field.len() as u64 == at)
                        .ok_or_else(|| {
                            Desync::new(format!("entry {id} has no {at} bytes at {path}"))
                        })?
                        .push_str(&text);
                }
            }
            EntryChange::Streaming { id, streaming } => {
                if let Some(index) = self.position(id) {
                    self.entries[index].streaming = streaming;
                }
            }
        }
        Ok(())
    }

    /// Changes happen near the end.
    fn position(&self, id: u64) -> Option<usize> {
        self.entries.iter().rposition(|entry| entry.id == id)
    }
}

impl Entry {
    /// The string at the JSON pointer `path`, which starts with the name of a
    /// field of the entry.
    fn field_mut(&mut self, path: &str) -> Option<&mut String> {
        let (root, rest) = if let Some(rest) = path.strip_prefix("/block") {
            (&mut self.block, rest)
        } else {
            (self.tool.as_mut()?, path.strip_prefix("/tool")?)
        };
        match root.pointer_mut(rest)? {
            Value::String(text) => Some(text),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: u64, text: &str) -> Entry {
        Entry {
            id,
            kind: "assistant".into(),
            streaming: false,
            saved: true,
            waiting: false,
            history: None,
            block: json!({ "Text": { "content": text } }),
            tool: None,
        }
    }

    fn update(cursor: &str, reset: bool, changes: Vec<EntryChange>) -> Update {
        Update {
            cursor: Cursor(cursor.into()),
            reset,
            transcript: Some(TranscriptUpdate {
                records: 5,
                changes,
            }),
            ..Update::default()
        }
    }

    #[test]
    fn a_change_that_does_not_fit_makes_the_mirror_start_over() {
        let mut mirror = Mirror::default();
        assert!(mirror.apply(update("0", false, Vec::new())).is_err());

        let insert = EntryChange::Insert {
            after: None,
            entry: entry(4, "héllo"),
        };
        mirror
            .apply(update("1", true, vec![insert.clone()]))
            .unwrap();
        assert_eq!(mirror.earlier(), 4);

        let append = |at| EntryChange::Append {
            id: 4,
            path: "/block/Text/content".into(),
            at,
            text: "!".into(),
        };
        mirror.apply(update("2", false, vec![append(6)])).unwrap();
        assert_eq!(mirror.entries(), [entry(4, "héllo!")]);

        assert!(mirror.apply(update("3", false, vec![append(6)])).is_err());
        assert_eq!(mirror, Mirror::default());
        mirror.apply(update("4", true, vec![insert])).unwrap();
        assert_eq!(mirror.entries(), [entry(4, "héllo")]);
    }

    #[test]
    fn changes_before_the_known_end_only_move_the_count() {
        let mut mirror = Mirror::default();
        let insert = |after, id| EntryChange::Insert {
            after,
            entry: entry(id, ""),
        };
        mirror
            .apply(update("1", true, vec![insert(None, 7)]))
            .unwrap();
        let mut earlier = update(
            "2",
            false,
            vec![
                insert(None, 8),
                insert(Some(8), 9),
                EntryChange::Remove { id: 1 },
                EntryChange::Put {
                    entry: entry(2, "changed"),
                },
            ],
        );
        earlier.transcript.as_mut().unwrap().records = 6;
        mirror.apply(earlier).unwrap();
        assert_eq!(mirror.entries(), [entry(7, "")]);
        assert_eq!(mirror.earlier(), 5);
    }
}
