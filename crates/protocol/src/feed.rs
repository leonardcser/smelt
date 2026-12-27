//! What a session tells the clients that follow it.
//!
//! There is one message, an [`Update`]. A snapshot is an update that starts
//! from nothing. [`Mirror`] applies updates, so a client of any kind ends with
//! what the session holds.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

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
    pub changed: Option<String>,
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
    /// [`Page::prompt`] above the ones it brings. It may lack that when it can't
    /// be read, and then the client has to ask.
    // COMPAT(feed-page): a session of 0.12 calls it `earlier`.
    #[serde(default, alias = "earlier", skip_serializing_if = "Option::is_none")]
    pub page: Option<Box<Page>>,
    /// The entries that the client asked for can't be read now. The session
    /// tries again, and they come with a later update.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// What changed in the transcript of the agent that the client watches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentUpdate>,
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
#[serde(untagged)]
pub enum Wanted {
    Before(Earlier),
    /// The ones right after this one.
    After {
        after: u64,
    },
    /// The ones around a place, instead of all that the client has.
    At {
        at: Place,
    },
}

impl Wanted {
    pub fn before(before: u64) -> Self {
        Self::Before(Earlier::before(before))
    }

    /// Whether a client still wants it after it had to start over, and lost the
    /// entries it had.
    pub fn outlasts_reset(&self) -> bool {
        matches!(self, Self::At { .. })
    }

    /// Whether a page for `self` is what a client gets that wants `other`.
    pub fn answers(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Before(page), Self::Before(wanted)) => page.before == wanted.before,
            _ => self == other,
        }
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

/// Entries that come before one that the client has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Earlier {
    /// The ones right before this one.
    pub before: u64,
    /// All of them back to this one, as far as one update can. Otherwise some.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<u64>,
}

impl Earlier {
    pub fn before(before: u64) -> Self {
        Self {
            before,
            through: None,
        }
    }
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

/// Entries that follow each other, oldest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    /// What the client asked for.
    #[serde(flatten)]
    pub wanted: Wanted,
    pub entries: Vec<Entry>,
    /// Saved entries before these. `None` when the transcript no longer has the
    /// entry that the client named.
    // COMPAT(feed-page): a session of 0.12 never tells it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<u64>,
    /// The transcript ends with these.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end: bool,
    /// The last message of the user that comes before all of these. Entries that
    /// come `after` one do not tell it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
}

impl Page {
    /// Whether the transcript no longer has what the client named.
    pub fn is_gone(&self) -> bool {
        self.first.is_none() && self.entries.is_empty()
    }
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

/// What a client knows of a session. Of the transcript, that is entries that
/// follow each other, at first the latest ones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mirror {
    cursor: Option<Cursor>,
    parts: BTreeMap<String, Value>,
    records: u64,
    /// Saved entries before the known ones.
    first: u64,
    entries: Vec<Entry>,
    /// The transcript ends with the known entries.
    end: bool,
    prompt: Option<Prompt>,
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
        self.prompt.as_ref()
    }

    /// Saved entries before the first known one.
    pub fn earlier(&self) -> u64 {
        self.first
    }

    /// The entry to ask about for what comes before the known ones. `None` when
    /// all are known.
    pub fn earliest(&self) -> Option<u64> {
        let first = self.entries.first()?;
        (self.first > 0).then_some(first.id)
    }

    /// The entry to ask about for what comes after the known ones. `None` when the
    /// transcript ends with them.
    pub fn latest(&self) -> Option<u64> {
        let last = self.entries.last()?;
        (!self.end).then_some(last.id)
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
                end: true,
                ..Self::default()
            };
        } else if self.cursor.is_none() {
            return Err(Desync::new("nothing is known yet"));
        }
        self.parts.extend(update.parts);
        if let Some(transcript) = update.transcript {
            let complete = self.first == 0 && self.end;
            for change in transcript.changes {
                self.change(change)?;
            }
            self.records = transcript.records;
            self.count();
            if self.entries.is_empty() && !complete {
                return Err(Desync::new("no known entry is left"));
            }
        }
        if let Some(page) = update.page {
            self.show_page(*page)?;
            self.count();
        }
        self.cursor = Some(update.cursor);
        Ok(())
    }

    fn known_records(&self) -> u64 {
        self.entries.iter().filter(|entry| entry.saved).count() as u64
    }

    /// Brings `first` up to date.
    fn count(&mut self) {
        let others = self.records.saturating_sub(self.known_records());
        // Without the end, only a page tells on which side the others are.
        self.first = match self.end {
            true => others,
            false => self.first.min(others),
        };
    }

    /// Adds the page, unless the entry that it is next to is no longer the outer
    /// one.
    fn show_page(&mut self, page: Page) -> Result<(), Desync> {
        let gone = page.is_gone();
        let known_before = match page.wanted {
            Wanted::Before(Earlier { before, .. }) => {
                if self.entries.first().is_none_or(|entry| entry.id != before) {
                    return Ok(());
                }
                0
            }
            Wanted::After { after } => {
                if self.latest() != Some(after) {
                    return Ok(());
                }
                self.known_records()
            }
            // Nothing takes the place of what is known.
            Wanted::At { .. } if gone => return Ok(()),
            Wanted::At { .. } => {
                self.entries.clear();
                0
            }
        };
        if gone {
            return Err(Desync::new("the session lacks a known entry"));
        }
        if let Some(first) = page.first {
            self.first = first.saturating_sub(known_before);
        }
        match page.wanted {
            Wanted::After { .. } => self.entries.extend(page.entries),
            _ => {
                self.entries.splice(..0, page.entries);
                self.prompt = page.prompt;
            }
        }
        if !matches!(page.wanted, Wanted::Before(_)) {
            self.end = page.end;
        }
        Ok(())
    }

    fn change(&mut self, change: EntryChange) -> Result<(), Desync> {
        match change {
            EntryChange::Remove { id } => {
                self.prompt.take_if(|prompt| prompt.id == id);
                if let Some(index) = self.position(id) {
                    self.entries.remove(index);
                }
            }
            EntryChange::Insert { after, entry } => {
                let index = match after {
                    Some(id) => self.position(id).map(|index| index + 1),
                    None => (self.first == 0).then_some(0),
                };
                if self.position(entry.id).is_some() {
                    return Err(Desync::new(format!("entry {} is already there", entry.id)));
                }
                match index {
                    Some(index) => self.entries.insert(index, entry),
                    // It is not next to what the mirror knows.
                    None if !self.entries.is_empty() && (self.first > 0 || !self.end) => {}
                    None => {
                        let id = entry.id;
                        return Err(Desync::new(format!("entry {id} follows an unknown one")));
                    }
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
