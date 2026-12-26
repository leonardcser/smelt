//! The transcript as the clients that follow its session receive it.
//!
//! An update is built from the change log and the blocks as they are now, so
//! nothing is kept for a client and one that falls behind gets fewer, larger
//! updates.

use crate::transcript_content::{ContentId, SharedContentSlice, TranscriptContent};
use crate::transcript_model::{
    Block, BlockHistory, BlockId, BlockOrigin, Change, ContentChannel, Status, ToolState,
    TranscriptBlockRecordWithId,
};
use protocol::feed::{Desync, Earlier, Entry, EntryChange, Page, Prompt, TranscriptUpdate, Update};
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// A block as another history has it.
type Contents = (Block, Option<BlockOrigin>, Option<ToolState>);

/// What happened to a block that a client knows.
#[derive(Default)]
struct Touched {
    replaced: bool,
    status: bool,
    /// Where the text that each content gained starts.
    appended: Vec<(ContentId, ContentChannel, usize)>,
}

impl BlockHistory {
    /// The latest entries, up to about `bytes` of them.
    pub fn latest_entries(&self, bytes: usize) -> TranscriptUpdate {
        let records = self.record_count() as u64;
        let mut blocks = self.blocks().iter().rev().copied().peekable();
        let mut latest = Vec::new();
        let (mut size, mut saved) = (0, 0);
        // Whether anything comes before the first entry shows in the count of
        // saved ones, so blocks that are not saved never stay out alone.
        while let Some(id) = blocks.next_if(|_| size < bytes || saved == records) {
            size += self.entry_bytes(id);
            saved += u64::from(self.is_persisted(id));
            latest.push(id);
        }
        let mut after = None;
        let changes = latest
            .into_iter()
            .rev()
            .map(|id| EntryChange::Insert {
                after: after.replace(id.get()),
                entry: self.entry(id),
            })
            .collect();
        TranscriptUpdate { records, changes }
    }

    /// The changes since [`Self::change_revision`] was `revision`. `None` when
    /// they can no longer be told, and the client has to start over.
    pub fn entry_changes(&self, revision: u64) -> Option<TranscriptUpdate> {
        let mut inserted = HashSet::new();
        let mut removed = Vec::new();
        let mut touched = HashMap::<BlockId, Touched>::new();
        for change in self.changes_since(revision)? {
            match change {
                Change::Inserted(id) => {
                    inserted.insert(id);
                }
                Change::Removed(id) => {
                    touched.remove(&id);
                    if !inserted.remove(&id) {
                        removed.push(id);
                    }
                }
                // A copy reads the arguments from their raw text.
                Change::Appended {
                    channel: ContentChannel::DraftField,
                    ..
                } => {}
                Change::Appended {
                    id,
                    content_id,
                    channel,
                    at,
                } => {
                    let appended = &mut touched.entry(id).or_default().appended;
                    if !appended.iter().any(|(known, ..)| *known == content_id) {
                        appended.push((content_id, channel, at));
                    }
                }
                Change::Replaced(id) => touched.entry(id).or_default().replaced = true,
                Change::Status(id) => touched.entry(id).or_default().status = true,
            }
        }

        let mut changes = removed
            .into_iter()
            .map(|id| EntryChange::Remove { id: id.get() })
            .collect::<Vec<_>>();
        let mut placed = inserted
            .iter()
            .map(|id| {
                self.placement(*id)
                    .map(|(order, after)| (order, after, *id))
            })
            .collect::<Option<Vec<_>>>()?;
        // In order, so the entry before each one is known when it arrives.
        placed.sort_unstable();
        changes.extend(
            placed
                .into_iter()
                .map(|(_, after, id)| EntryChange::Insert {
                    after: after.map(BlockId::get),
                    entry: self.entry(id),
                }),
        );
        let mut touched = touched
            .into_iter()
            .filter(|(id, _)| !inserted.contains(id))
            .collect::<Vec<_>>();
        touched.sort_unstable_by_key(|(id, _)| *id);
        for (id, touched) in touched {
            // A block that left memory can no longer be told.
            self.block(id)?;
            let Some(appended) = self.appended_text(id, &touched) else {
                changes.push(EntryChange::Put {
                    entry: self.entry(id),
                });
                continue;
            };
            changes.extend(appended);
            if touched.status {
                changes.push(EntryChange::Streaming {
                    id: id.get(),
                    streaming: self.is_streaming(id),
                });
            }
        }
        Some(TranscriptUpdate {
            records: self.record_count() as u64,
            changes,
        })
    }

    /// The text that block `id` gained, or `None` when it has to be sent whole.
    fn appended_text(&self, id: BlockId, touched: &Touched) -> Option<Vec<EntryChange>> {
        if touched.replaced {
            return None;
        }
        let appended = touched.appended.iter();
        appended
            .map(|(content_id, channel, at)| {
                let (path, content) = self.content_path(id, *content_id, *channel)?;
                // Text that starts a field may also have added the field.
                if *at == 0 || *at > content.len() {
                    return None;
                }
                Some(EntryChange::Append {
                    id: id.get(),
                    path: path.into(),
                    at: *at as u64,
                    text: content.read().slice(*at..content.len()).into_owned(),
                })
            })
            .collect()
    }

    /// Where an entry holds the content `content_id` of block `id`.
    fn content_path(
        &self,
        id: BlockId,
        content_id: ContentId,
        channel: ContentChannel,
    ) -> Option<(&'static str, &TranscriptContent)> {
        let block = self.block(id)?;
        let (path, content) = match (channel, block) {
            (ContentChannel::Primary, Block::Text { content }) => ("/block/Text/content", content),
            (ContentChannel::Primary, Block::Thinking { content, .. }) => {
                ("/block/Thinking/content", content)
            }
            (ContentChannel::ExecOutput, Block::Exec { output, .. }) => {
                ("/block/Exec/output", output)
            }
            (ContentChannel::DraftArguments, Block::ToolDraft(draft)) => {
                ("/block/ToolDraft/raw_arguments", &draft.raw_arguments)
            }
            (ContentChannel::ToolOutput, _) => {
                let output = self.tool_state(id)?.output.as_deref()?;
                ("/tool/output/content", &output.content)
            }
            _ => return None,
        };
        (content.id() == content_id).then_some((path, content))
    }

    fn is_streaming(&self, id: BlockId) -> bool {
        self.status(id) == Some(Status::Streaming)
    }

    /// Whether more text may follow in `id`, if it is known.
    pub fn set_streaming(&mut self, id: BlockId, streaming: bool) {
        if self.contains(id) && self.is_streaming(id) != streaming {
            self.set_status(
                id,
                if streaming {
                    Status::Streaming
                } else {
                    Status::Done
                },
            );
        }
    }

    fn entry_bytes(&self, id: BlockId) -> usize {
        let block = self.block(id).map_or(0, |block| {
            crate::transcript_model::block_retained_bytes(block)
        });
        let tool = self.tool_state(id).map_or(0, |state| {
            crate::transcript_model::tool_state_retained_bytes(state)
        });
        block + tool
    }

    fn entry(&self, id: BlockId) -> Entry {
        let block = self.block(id).expect("an entry shows a resident block");
        let entry = entry(id, block, self.block_origin(id), self.tool_state(id));
        Entry {
            streaming: self.is_streaming(id),
            saved: self.is_persisted(id),
            waiting: self.is_pending(id),
            ..entry
        }
    }

    /// The entries that `wanted` names, up to about `bytes` of them, as the
    /// session holds them now. What left memory is read from the store with
    /// [`EarlierEntries::read`].
    pub fn earlier_entries(&self, wanted: Earlier, bytes: usize) -> EarlierEntries {
        let before = BlockId::new(wanted.before);
        let resident = self.resident_blocks().collect::<Vec<_>>();
        let position = resident.iter().position(|(_, id, _)| *id == before);
        let mut earlier = EarlierEntries {
            wanted,
            start: None,
            entries: VecDeque::new(),
            prompts: Vec::new(),
            resident_from: usize::MAX,
            bytes,
            kept: Vec::new(),
            stored: self.stored_layout().is_some(),
        };
        let mut rest = &resident[..];
        if let Some(position) = position {
            let (record, _, persisted) = resident[position];
            // Newest first, for as long as memory has every one.
            let mut start = (record, persisted.then_some(before));
            rest = &resident[..position];
            while let Some((&(record, id, persisted), older)) = rest.split_last() {
                let next = start.0 - usize::from(persisted);
                // What is never saved shows in no count, so it can't stay out alone.
                if (earlier.bytes == 0 && start.0 > 0) || record != next {
                    break;
                }
                earlier.push(self.entry(id), self.entry_bytes(id));
                if persisted {
                    start = (record, Some(id));
                }
                rest = older;
            }
            earlier.start = Some(start);
            let records = rest.iter().rev().filter(|(_, _, persisted)| *persisted);
            let run = (0..start.0).rev().zip(records);
            let run = run.take_while(|(expected, (record, ..))| expected == record);
            earlier.resident_from = start.0 - run.count();
        }
        if !earlier.has_entries() {
            earlier.kept = rest
                .iter()
                .filter(|(_, id, persisted)| !persisted || self.is_unsaved(*id))
                .map(|(record, id, persisted)| (*record, *persisted, self.entry(*id)))
                .collect();
        }
        earlier.prompts = rest
            .iter()
            .filter(|(_, id, _)| self.block_kind(*id) == Some(PROMPT_KIND))
            .filter_map(|(record, id, persisted)| {
                let prompt = prompt(id.get(), self.first_line(*id)?)?;
                Some(((*record, *persisted), prompt))
            })
            .collect();
        earlier
    }

    /// Makes the records from `start` on equal to those of `other`. A block
    /// that only gained text keeps the text it had, so a client gets no more
    /// than what is new.
    pub fn take_over(&mut self, start: usize, other: &BlockHistory) {
        let known = self.resident_records().skip(start).map(|(_, id)| id);
        let mut known = known.collect::<Vec<_>>().into_iter();
        for (_, theirs) in other.resident_records() {
            let copy = (
                other.block(theirs).expect("a resident record").clone(),
                other.block_origin(theirs),
                other.tool_state(theirs).cloned(),
            );
            match known.next() {
                Some(id) => self.turn_into(id, copy),
                None => {
                    let (block, origin, tool) = copy;
                    let id = self.push(block.clone());
                    self.replace_copy(id, block, origin, tool);
                }
            }
        }
        known.for_each(|id| self.remove_block(id));
    }

    fn turn_into(&mut self, id: BlockId, (block, origin, tool): Contents) {
        let same = self.block_origin(id) == origin && self.tool_state(id) == tool.as_ref();
        let known = self.block(id).expect("a resident record");
        if same && *known == block {
            return;
        }
        let gained = same.then(|| gained_text(known, &block)).flatten();
        match gained {
            Some(gained) => {
                self.append_live_text_segments(id, [&*gained]);
            }
            None => self.replace_copy(id, block, origin, tool),
        }
    }
}

/// The text that makes `known` equal to `now`, if it only lacks some at its end.
fn gained_text(known: &Block, now: &Block) -> Option<String> {
    let (known, now) = match (known, now) {
        (Block::Text { content }, Block::Text { content: now }) => (content, now),
        (
            Block::Thinking {
                title: None,
                content,
                kind,
                ..
            },
            Block::Thinking {
                title: None,
                content: now,
                kind: same,
                ..
            },
        ) if kind == same => (content, now),
        _ => return None,
    };
    let now = now.snapshot();
    Some(now.strip_prefix(&known.snapshot())?.to_owned())
}

/// The kind of the entries that hold what the user said.
const PROMPT_KIND: &str = "user";

/// How long the text of a [`Prompt`] may get.
const PROMPT_BYTES: usize = 512;

/// `None` for a message without text.
fn prompt(id: u64, first_line: String) -> Option<Prompt> {
    let text = smelt_buffer::text::grapheme_prefix(&first_line, PROMPT_BYTES).to_owned();
    (!text.is_empty()).then_some(Prompt { id, text })
}

/// `block` as a finished, saved entry.
fn entry(
    id: BlockId,
    block: &Block,
    origin: Option<BlockOrigin>,
    tool: Option<&ToolState>,
) -> Entry {
    let json =
        |value: Result<serde_json::Value, _>| value.expect("transcript blocks are saved as JSON");
    Entry {
        id: id.get(),
        kind: block.kind().into(),
        streaming: false,
        saved: true,
        waiting: false,
        history: match origin {
            Some(BlockOrigin::History(index)) => Some(index as u64),
            _ => None,
        },
        block: json(serde_json::to_value(block)),
        tool: tool.map(|state| {
            let mut tool = json(serde_json::to_value(state));
            if state.in_background {
                tool["in_background"] = true.into();
            }
            tool
        }),
    }
}

/// Keeps a [`BlockHistory`] equal to the one of a session that it follows, as
/// [`Mirror`](protocol::feed::Mirror) does for plain data.
#[derive(Debug, Default)]
pub struct Replica {
    /// Whether an update arrived since it last had to start over.
    started: bool,
    /// Saved entries of the whole transcript.
    records: u64,
    /// The last message of the user before the known entries.
    prompt: Option<Prompt>,
    /// Whether the session told `prompt`, or that there is none.
    prompt_known: bool,
    /// The calls that run, with how long each ran by when the session said so.
    running: HashMap<BlockId, (Duration, Instant)>,
}

impl Replica {
    /// Saved entries before the first one in `history`.
    pub fn earlier(&self, history: &BlockHistory) -> u64 {
        self.records.saturating_sub(history.record_count() as u64)
    }

    /// The last message of the user before the first entry in `history`.
    pub fn prompt(&self) -> Option<&Prompt> {
        self.prompt.as_ref()
    }

    /// Whether [`Self::prompt`] is up to date. If not, a page of earlier entries
    /// brings it.
    pub fn prompt_known(&self) -> bool {
        self.prompt_known
    }

    /// The entry to ask for more before, while there are any.
    pub fn earliest(&self, history: &BlockHistory) -> Option<u64> {
        let first = history.resident_blocks().next()?.1;
        (self.earlier(history) > 0).then_some(first.get())
    }

    /// Shows how long the running calls take by `now`, of which the session
    /// says nothing.
    pub fn pass_time(&mut self, history: &mut BlockHistory, now: Instant) {
        self.running.retain(|id, (elapsed, at)| {
            history.sync_elapsed(*id, *elapsed + now.saturating_duration_since(*at));
            runs(history, *id).is_some()
        });
    }

    /// Applies what arrived at `now`. After an error, follow again without a
    /// cursor.
    pub fn apply(
        &mut self,
        history: &mut BlockHistory,
        update: &Update,
        now: Instant,
    ) -> Result<(), Desync> {
        let applied = self.try_apply(history, update);
        let entries = update.transcript.iter().flat_map(|it| &it.changes);
        let entries = entries.filter_map(|change| match change {
            EntryChange::Insert { entry, .. } | EntryChange::Put { entry } => Some(entry),
            _ => None,
        });
        for entry in entries.filter(|entry| entry.tool.is_some()) {
            let id = BlockId::new(entry.id);
            if let Some(elapsed) = runs(history, id) {
                self.running.insert(id, (elapsed, now));
            }
        }
        if applied.is_err() {
            *self = Self::default();
        }
        applied
    }

    fn try_apply(&mut self, history: &mut BlockHistory, update: &Update) -> Result<(), Desync> {
        if update.reset {
            history.clear();
            *self = Self {
                started: true,
                ..Self::default()
            };
        } else if !self.started {
            return Err(Desync::new("nothing is known yet"));
        }
        if let Some(transcript) = &update.transcript {
            let complete = self.earlier(history) == 0;
            for change in &transcript.changes {
                if let EntryChange::Remove { id } = change {
                    let removed = self.prompt.take_if(|prompt| prompt.id == *id);
                    self.prompt_known &= removed.is_none();
                }
                apply_change(history, change, complete)?;
            }
            self.records = transcript.records;
        }
        if let Some(page) = &update.earlier {
            let first = history.resident_blocks().next().map(|(_, id, _)| id.get());
            if first == Some(page.before) {
                let mut after = None;
                for entry in &page.entries {
                    insert(history, after, entry)?;
                    after = Some(BlockId::new(entry.id));
                }
                self.prompt.clone_from(&page.prompt);
                self.prompt_known = true;
            }
        }
        Ok(())
    }
}

/// How long the call `id` ran as `history` has it, while its time goes on.
fn runs(history: &BlockHistory, id: BlockId) -> Option<Duration> {
    let state = history.tool_state(id)?;
    let elapsed = state.elapsed.unwrap_or_default();
    state.elapsed_active.then_some(elapsed)
}

/// `complete` means that no entry comes before the first one in `history`.
fn apply_change(
    history: &mut BlockHistory,
    change: &EntryChange,
    complete: bool,
) -> Result<(), Desync> {
    match change {
        EntryChange::Remove { id } => history.remove_block(BlockId::new(*id)),
        EntryChange::Insert { after, entry } => {
            let after = after.map(BlockId::new);
            match after {
                Some(after) if !history.contains(after) => {
                    // What the copy knows starts after it, unless it is complete.
                    if complete {
                        let id = entry.id;
                        return Err(Desync::new(format!("entry {id} follows an unknown one")));
                    }
                }
                None if !complete => {}
                after => insert(history, after, entry)?,
            }
        }
        EntryChange::Put { entry } => {
            let id = BlockId::new(entry.id);
            if history.contains(id) {
                let (block, origin, tool) = received(entry);
                history.replace_copy(id, block, origin, tool);
                history.set_streaming(id, entry.streaming);
            }
        }
        EntryChange::Append { id, path, at, text } => {
            let block = BlockId::new(*id);
            if history.contains(block) && !append(history, block, path, *at as usize, text) {
                return Err(Desync::new(format!(
                    "entry {id} has no {at} bytes at {path}"
                )));
            }
        }
        EntryChange::Streaming { id, streaming } => {
            history.set_streaming(BlockId::new(*id), *streaming);
        }
    }
    Ok(())
}

fn insert(history: &mut BlockHistory, after: Option<BlockId>, entry: &Entry) -> Result<(), Desync> {
    let id = BlockId::new(entry.id);
    if history.contains(id) {
        return Err(Desync::new(format!("entry {} is already there", entry.id)));
    }
    let (block, origin, tool) = received(entry);
    history.insert_copy(id, after, block.clone(), origin);
    if tool.is_some() {
        history.replace_copy(id, block, origin, tool);
    }
    history.set_streaming(id, entry.streaming);
    Ok(())
}

/// Adds `text` to a field that is `at` bytes long. False when it is not.
fn append(history: &mut BlockHistory, id: BlockId, path: &str, at: usize, text: &str) -> bool {
    let channel = match path {
        "/block/Text/content" | "/block/Thinking/content" => ContentChannel::Primary,
        "/block/Exec/output" => ContentChannel::ExecOutput,
        "/tool/output/content" => ContentChannel::ToolOutput,
        "/block/ToolDraft/raw_arguments" => ContentChannel::DraftArguments,
        _ => return false,
    };
    if history.content(id, channel).map(TranscriptContent::len) != Some(at) {
        return false;
    }
    match channel {
        ContentChannel::Primary => {
            history.append_live_text_segments(id, [text]);
        }
        ContentChannel::DraftArguments => {
            history.append_tool_draft(id, None, None, text.to_owned());
        }
        channel => {
            let chunk = SharedContentSlice::from_owned(text.to_owned());
            history.append_live_output_slice(id, channel, chunk, false);
        }
    }
    true
}

/// `entry` as a block of its kind. A kind from a newer version of smelt shows
/// as a line that says so.
fn received(entry: &Entry) -> Contents {
    let block = Block::deserialize(&entry.block).unwrap_or_else(|_| Block::Text {
        content: format!(
            "*This version of smelt cannot show this `{}` entry.*",
            entry.kind
        )
        .into(),
    });
    let origin = match entry.history {
        Some(index) => Some(BlockOrigin::History(index as usize)),
        None if entry.saved => None,
        None if entry.waiting => Some(BlockOrigin::Pending),
        None => Some(BlockOrigin::Accepted),
    };
    let tool = entry.tool.as_ref().and_then(|tool| {
        let mut state = ToolState::deserialize(tool).ok()?;
        state.in_background = tool["in_background"] == true;
        Some(state)
    });
    (block, origin, tool)
}

/// A page of entries, of which some may have to come from the store.
pub struct EarlierEntries {
    wanted: Earlier,
    /// The first record in the page or behind it, with its block. `None` while
    /// only the store knows where `before` is.
    start: Option<(usize, Option<BlockId>)>,
    entries: VecDeque<Entry>,
    /// Known messages of the user, oldest first: the record each one is or
    /// comes before, and whether it is saved.
    prompts: Vec<((usize, bool), Prompt)>,
    /// Memory has every record from this one up to where the page was before the
    /// store was read.
    resident_from: usize,
    /// How much more the page may hold.
    bytes: usize,
    /// Entries before `start` that the store lacks or holds an older version
    /// of, by their place.
    kept: Vec<(usize, bool, Entry)>,
    /// Whether the store numbers records as memory does.
    stored: bool,
}

impl EarlierEntries {
    /// Whether memory has all of the page.
    pub fn in_memory(&self) -> bool {
        // And every record between the page and the message before it.
        let prompt = self.prompts.last().map_or(0, |((record, _), _)| *record);
        self.has_entries() && prompt >= self.resident_from
    }

    fn has_entries(&self) -> bool {
        self.bytes == 0 || self.start.is_some_and(|(record, _)| record == 0)
    }

    fn push(&mut self, entry: Entry, bytes: usize) {
        self.bytes = match self.wanted.through == Some(entry.id) {
            true => 0,
            false => self.bytes.saturating_sub(bytes.max(1)),
        };
        self.entries.push_front(entry);
    }

    /// The page. `None` when it can't be read now. It has no entries when the
    /// transcript no longer has the one it was asked for.
    pub fn read(mut self, reader: Option<&smelt_store::SessionReader>) -> Option<Page> {
        if !self.in_memory() {
            let reader = reader.filter(|_| self.stored)?;
            reader
                .read_snapshot(|reader| self.read_stored(reader))
                .ok()??;
        }
        let start = self.start.map(|(record, _)| (record, true));
        let mut prompts = self.prompts.into_iter();
        let prompt = prompts.rfind(|(place, _)| Some(*place) < start);
        Some(Page {
            before: self.wanted.before,
            entries: self.entries.into(),
            prompt: prompt.map(|(_, prompt)| prompt),
        })
    }

    fn read_stored(
        &mut self,
        reader: &smelt_store::SessionReader,
    ) -> smelt_store::Result<Option<()>> {
        let start = match self.start {
            Some((start, block)) => {
                // Records may have moved since the page was asked for.
                let stored = reader.transcript_block_idx_at_record(start)?;
                if block.is_some_and(|block| stored != Some(block.get())) {
                    return Ok(None);
                }
                start
            }
            None => match reader.transcript_record_index_for_block_idx(self.wanted.before)? {
                Some(start) => {
                    self.start = Some((start, None));
                    start
                }
                None => return Ok(Some(())),
            },
        };
        let mut kept = std::mem::take(&mut self.kept);
        kept.retain(|(record, persisted, _)| (*record, *persisted) < (start, true));
        let rows = reader.transcript_before(start, self.bytes)?;
        let first = start - rows.len();
        for (at, row) in (first..start).zip(rows).rev() {
            // What sits between this record and the one after it.
            while let Some((_, _, local)) =
                kept.pop_if(|(record, persisted, _)| *record > at && !*persisted)
            {
                self.push(local, 0);
            }
            if self.bytes == 0 {
                break;
            }
            let bytes = row.bytes();
            if let Some((_, _, newer)) = kept.pop_if(|(record, ..)| *record == at) {
                self.push(newer, bytes);
                self.start = Some((at, None));
                continue;
            }
            let Ok(TranscriptBlockRecordWithId { block_id, record }) = row.try_into() else {
                return Ok(None);
            };
            let tool = record.tool_state.as_ref();
            self.push(entry(block_id, &record.block, record.origin, tool), bytes);
            self.start = Some((at, None));
        }
        if self.start.is_some_and(|(record, _)| record == 0) {
            // Entries that are never saved may come before every record.
            while let Some((_, _, local)) = kept.pop() {
                self.push(local, 0);
            }
        }
        self.find_stored_prompt(reader)?;
        Ok(Some(()))
    }

    /// Adds the last message of the user before the page that the store has.
    fn find_stored_prompt(
        &mut self,
        reader: &smelt_store::SessionReader,
    ) -> smelt_store::Result<()> {
        let Some((start, _)) = self.start else {
            return Ok(());
        };
        let found = reader.last_record_before(PROMPT_KIND, start)?;
        let Some((record, block, first_line)) = found else {
            return Ok(());
        };
        let place = (record, true);
        // Memory may hold a newer version.
        if let Err(at) = self
            .prompts
            .binary_search_by_key(&place, |(place, _)| *place)
        {
            if let Some(prompt) = prompt(block, first_line) {
                self.prompts.insert(at, (place, prompt));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::stream_parser::{StreamParser, ToolStart};
    use crate::content::transcript::Transcript;
    use crate::transcript_model::{ToolOutput, ToolStatus};
    use protocol::feed::{Cursor, Mirror};
    use std::time::Instant;

    /// The same numbers on every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }

        fn text(&mut self) -> String {
            let words = [
                "héllo ",
                "a\n",
                "\n\n",
                "```rust\n",
                "# title\n",
                "x",
                "- 界\n",
            ];
            (0..=self.below(5))
                .map(|_| words[self.below(words.len() as u64) as usize])
                .collect()
        }
    }

    /// A conversation as events change it.
    struct Conversation {
        transcript: Transcript,
        parser: StreamParser,
        calls: u64,
        running: Vec<protocol::InvocationId>,
        drafts: Vec<String>,
    }

    impl Conversation {
        fn new() -> Self {
            Self {
                transcript: Transcript::new(),
                parser: StreamParser::new(),
                calls: 0,
                running: Vec::new(),
                drafts: Vec::new(),
            }
        }

        fn start(&mut self) -> (ToolStart, protocol::InvocationId) {
            self.calls += 1;
            let invocation_id = protocol::InvocationId::new(self.calls);
            let start = ToolStart {
                invocation_id,
                call_id: format!("call-{}", self.calls),
                name: "bash".into(),
                summary: protocol::StyledLines::from_plain("bash"),
                args: [("command".into(), "ls".into())].into(),
                preview_output: None,
                called_at_ms: 1,
            };
            (start, invocation_id)
        }

        fn step(&mut self, random: &mut Random) {
            let now = Instant::now();
            let text = random.text();
            let blocks = self.transcript.history.blocks().to_vec();
            let any =
                (!blocks.is_empty()).then(|| blocks[random.below(blocks.len() as u64) as usize]);
            let running = (!self.running.is_empty())
                .then(|| random.below(self.running.len() as u64) as usize);
            let history = &mut self.transcript.history;
            match random.below(24) {
                0..=4 => self.parser.append_streaming_text(history, &text),
                5 => self.parser.append_streaming_thinking(history, &text),
                6 => self.parser.flush_streaming_text(history),
                7 => self.parser.flush_streaming_thinking(history),
                8 => {
                    let (start, invocation) = self.start();
                    let history = &mut self.transcript.history;
                    self.parser.start_tool(history, start, now);
                    self.running.push(invocation);
                }
                9 | 10 => {
                    if let Some(index) = running {
                        let invocation = self.running[index];
                        self.parser
                            .append_active_output_line(history, invocation, text);
                    }
                }
                11 => {
                    if let Some(index) = running {
                        let invocation = self.running.remove(index);
                        let output = ToolOutput::new(text, false, None);
                        self.parser.finish_tool(
                            history,
                            invocation,
                            ToolStatus::Ok,
                            Some(Box::new(output)),
                            None,
                            now,
                        );
                    }
                }
                12 => {
                    let shown = random.below(2) == 0;
                    self.parser
                        .set_active_in_background(history, |_| shown, now);
                }
                13 => {
                    self.calls += 1;
                    let stream = format!("draft-{}", self.calls);
                    self.parser.start_tool_draft(
                        history,
                        stream.clone(),
                        None,
                        Some("write".into()),
                        false,
                    );
                    self.parser.append_tool_draft(
                        history,
                        stream.clone(),
                        None,
                        None,
                        r#"{"n": 1, "a/b~c": ""#.into(),
                    );
                    self.drafts.push(stream);
                }
                14 | 15 => {
                    if let Some(stream) = self.drafts.last().cloned() {
                        let text = text.replace('\n', "\\n");
                        self.parser
                            .append_tool_draft(history, stream, None, None, text);
                    }
                }
                16 => {
                    self.drafts.clear();
                    self.parser.clear_tool_drafts(history);
                }
                17 => {
                    let note = Block::Text {
                        content: text.into(),
                    };
                    self.transcript.set_pending([note]);
                }
                18 => {
                    if let Some(id) = any {
                        self.transcript.insert_before(
                            id,
                            Block::CodeLine {
                                content: text,
                                lang: "rust".into(),
                            },
                        );
                    }
                }
                // A save lets older blocks leave memory.
                19 | 20 => {
                    let generation = history.capture_records(None).generation;
                    history.acknowledge_records(generation);
                    history.keep_latest(random.below(4_000) as usize);
                }
                21 => {
                    let records = history.record_count() as u64;
                    let keep = records - random.below(records.min(3) + 1);
                    self.parser = StreamParser::new();
                    self.running.clear();
                    self.drafts.clear();
                    self.transcript.truncate_records(keep as usize);
                }
                22 => {
                    self.transcript.push(Block::User {
                        text,
                        image_labels: Vec::new(),
                        command: false,
                        sent_at_ms: None,
                    });
                }
                _ => {
                    self.transcript.push_with_origin(
                        Block::CodeLine {
                            content: text,
                            lang: String::new(),
                        },
                        BlockOrigin::Accepted,
                    );
                }
            }
        }

        /// Brings the entries before `before` too, if memory has them.
        fn update(&self, cursor: Option<&Cursor>, before: Option<u64>, bytes: usize) -> Update {
            let history = &self.transcript.history;
            let changes =
                cursor.and_then(|cursor| history.entry_changes(cursor.0.parse().unwrap()));
            let reset = changes.is_none();
            let transcript = changes.unwrap_or_else(|| history.latest_entries(bytes));
            let (before, bytes) = match transcript.changes.first() {
                Some(EntryChange::Insert { entry, .. }) if reset => (Some(entry.id), 0),
                _ => (before.filter(|_| !reset), bytes),
            };
            let page = before.map(|before| history.earlier_entries(Earlier::before(before), bytes));
            Update {
                cursor: Cursor(history.change_revision().to_string()),
                reset,
                transcript: Some(transcript),
                earlier: page.and_then(|page| page.read(None)).map(Box::new),
                ..Update::default()
            }
        }
    }

    fn entries(history: &BlockHistory) -> Vec<Entry> {
        let blocks = history.resident_blocks();
        blocks.map(|(_, id, _)| history.entry(id)).collect()
    }

    /// The arguments of a draft are not told, only the text they are read from.
    fn assert_same_arguments(copy: &BlockHistory, told: &BlockHistory, context: &str) {
        fn arguments(history: &BlockHistory, id: BlockId) -> Option<Vec<(&str, bool, String)>> {
            let Block::ToolDraft(draft) = history.block(id)? else {
                return None;
            };
            let fields = draft.string_fields().iter();
            let read = fields.map(|it| (it.name.as_str(), it.complete, it.content.snapshot()));
            Some(read.collect())
        }
        for (_, id, _) in copy.resident_blocks() {
            assert_eq!(arguments(copy, id), arguments(told, id), "{context}");
        }
    }

    fn assert_same_entries(left: &[Entry], right: &[Entry], context: &str) {
        let differ = left.iter().zip(right).find(|(left, right)| left != right);
        assert!(differ.is_none(), "{context}: {differ:#?}");
        assert_eq!(left.len(), right.len(), "{context}");
    }

    #[test]
    fn a_client_that_keeps_disconnecting_ends_with_what_the_session_holds() {
        let mut resets = 0;
        let mut updates = 0;
        let (mut pages, mut prompts) = (0, 0);
        for seed in 1..=300 {
            let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ seed);
            let mut conversation = Conversation::new();
            // Some clients know only the end of the transcript.
            let bytes = if seed % 2 == 0 { usize::MAX } else { 2_000 };
            let mut mirror = Mirror::default();
            let (mut replica, mut copy) = (Replica::default(), BlockHistory::default());
            for step in 0..400 {
                conversation.step(&mut random);
                match random.below(8) {
                    0..=2 => {
                        let before = mirror.earliest().filter(|_| random.below(4) == 0);
                        let update = conversation.update(mirror.cursor(), before, bytes);
                        updates += 1;
                        pages += usize::from(!update.reset && update.earlier.is_some());
                        resets += usize::from(update.reset);
                        let sent = serde_json::to_string(&update).unwrap();
                        let update: Update = serde_json::from_str(&sent).unwrap();
                        let context = format!("seed {seed}, step {step}");
                        let applied = replica.apply(&mut copy, &update, Instant::now());
                        applied.unwrap_or_else(|error| panic!("{context}: {error}"));
                        mirror
                            .apply(update)
                            .unwrap_or_else(|error| panic!("{context}: {error}"));
                        assert_same_entries(&entries(&copy), mirror.entries(), &context);
                        let told = &conversation.transcript.history;
                        assert_same_arguments(&copy, told, &context);
                        assert_eq!(replica.earlier(&copy), mirror.earlier(), "{context}");
                        assert_eq!(replica.prompt(), mirror.prompt(), "{context}");
                        prompts += usize::from(mirror.prompt().is_some());
                        assert!(copy.residence_is_consistent(), "{context}");
                        assert_eq!(copy.first_record(), 0, "{context}");
                    }
                    // The session sent an update that never arrived.
                    3 => drop(conversation.update(mirror.cursor(), None, bytes)),
                    _ => {}
                }
            }
            let update = conversation.update(mirror.cursor(), None, bytes);
            mirror.apply(update).unwrap();

            let mut latest = Mirror::default();
            latest
                .apply(conversation.update(None, None, usize::MAX))
                .unwrap();
            let common = mirror.entries().len().min(latest.entries().len());
            let end =
                |mirror: &Mirror| mirror.entries()[mirror.entries().len() - common..].to_vec();
            assert_same_entries(&end(&mirror), &end(&latest), &format!("seed {seed}"));
            let known = mirror.entries().iter().filter(|entry| entry.saved).count();
            assert_eq!(
                mirror.earlier() + known as u64,
                conversation.transcript.history.record_count() as u64,
                "seed {seed}"
            );
        }
        assert!(resets * 4 < updates, "{resets} of {updates} started over");
        assert!(
            pages > 100 && prompts > 100,
            "{pages} pages, {prompts} prompts"
        );
    }

    #[test]
    fn a_copy_with_an_entry_of_its_own_starts_over() {
        for seed in 1..=100 {
            let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ seed);
            let mut conversation = Conversation::new();
            let (mut replica, mut copy) = (Replica::default(), BlockHistory::default());
            let mut cursor = None;
            let mut starts_over = 0;
            for step in 0..200 {
                conversation.step(&mut random);
                if step == 100 {
                    // The session gives its next entry the same ID.
                    let id = BlockId::new(conversation.transcript.history.next_id);
                    let last = copy.resident_blocks().last().map(|(_, id, _)| id);
                    let block = Block::Text {
                        content: "a stray entry".to_string().into(),
                    };
                    copy.insert_copy(id, last, block, None);
                }
                let update = conversation.update(cursor.as_ref(), None, usize::MAX);
                let applied = replica.apply(&mut copy, &update, Instant::now());
                cursor = applied.is_ok().then_some(update.cursor);
                starts_over += usize::from(applied.is_err());
            }
            let mut latest = BlockHistory::default();
            let update = conversation.update(None, None, usize::MAX);
            Replica::default()
                .apply(&mut latest, &update, Instant::now())
                .unwrap();
            let (copy, latest) = (entries(&copy), entries(&latest));
            let common = copy.len().min(latest.len());
            let end = |entries: &[Entry]| entries[entries.len() - common..].to_vec();
            assert_same_entries(&end(&copy), &end(&latest), &format!("seed {seed}"));
            assert!(starts_over <= 1, "seed {seed}: {starts_over}");
        }
    }

    #[test]
    fn the_time_of_a_running_call_passes_without_updates() {
        let mut parser = StreamParser::new();
        let mut history = BlockHistory::default();
        let told = Instant::now();
        let id = protocol::InvocationId::new(1);
        let start = ToolStart {
            invocation_id: id,
            call_id: "call".into(),
            name: "bash".into(),
            summary: "bash".into(),
            args: HashMap::new(),
            preview_output: None,
            called_at_ms: 0,
        };
        let seconds = Duration::from_secs;
        parser.start_tool(&mut history, start, told - seconds(3));
        parser.sync_active_tool_elapsed(&mut history, told);

        let (mut replica, mut copy) = (Replica::default(), BlockHistory::default());
        let elapsed = |copy: &BlockHistory| copy.tool_state(copy.blocks()[0]).unwrap().elapsed;
        let latest = |history: &BlockHistory| Update {
            reset: true,
            transcript: Some(history.latest_entries(usize::MAX)),
            ..Update::default()
        };
        // The clock of the copy may run on its own.
        let heard = told + seconds(60);
        replica.apply(&mut copy, &latest(&history), heard).unwrap();
        replica.pass_time(&mut copy, heard + seconds(2));
        assert_eq!(elapsed(&copy), Some(seconds(5)));

        parser.set_active_tools_paused(&mut history, true, told + seconds(4));
        replica.apply(&mut copy, &latest(&history), heard).unwrap();
        replica.pass_time(&mut copy, heard + seconds(30));
        assert_eq!(elapsed(&copy), Some(seconds(7)));
    }

    #[test]
    fn taking_over_another_transcript_tells_only_what_differs() {
        use crate::content::transcript::Transcript;
        let transcript = |blocks: &[(&str, Option<usize>)]| {
            let mut transcript = Transcript::new();
            for (text, index) in blocks {
                let content = TranscriptContent::from(*text);
                let block = Block::Text { content };
                match index {
                    Some(index) => transcript.push_with_origin(block, BlockOrigin::History(*index)),
                    None => transcript.push(block),
                };
            }
            transcript.history
        };
        let mut copy = transcript(&[("kept", Some(0)), ("gro", None), ("gone", None)]);
        let known = copy.change_revision();
        let ids = copy.blocks().to_vec();

        copy.take_over(1, &transcript(&[("growing", None)]));
        assert_eq!(
            copy.entry_changes(known).unwrap().changes,
            [
                EntryChange::Remove { id: ids[2].get() },
                EntryChange::Append {
                    id: ids[1].get(),
                    path: "/block/Text/content".into(),
                    at: 3,
                    text: "wing".into(),
                },
            ]
        );

        let known = copy.change_revision();
        let settled = transcript(&[("kept", Some(0)), ("growing", Some(1)), ("new", Some(2))]);
        copy.take_over(0, &settled);
        let changes = copy.entry_changes(known).unwrap().changes;
        let [EntryChange::Insert { after, .. }, EntryChange::Put { entry }] = &changes[..] else {
            panic!("{changes:?}")
        };
        assert_eq!((*after, entry.history), (Some(entry.id), Some(1)));
        assert_eq!(entry.id, ids[1].get());
    }

    #[test]
    fn a_growing_answer_sends_only_its_new_text() {
        let mut conversation = Conversation::new();
        let history = &mut conversation.transcript.history;
        conversation.parser.append_streaming_text(history, "Hello");
        let known = history.change_revision();
        conversation.parser.append_streaming_text(history, ", you");
        conversation.parser.append_streaming_text(history, " two");
        conversation.parser.flush_streaming_text(history);
        let id = history.blocks()[0].get();
        assert_eq!(
            history.entry_changes(known).unwrap().changes,
            [
                EntryChange::Append {
                    id,
                    path: "/block/Text/content".into(),
                    at: 5,
                    text: ", you two".into(),
                },
                EntryChange::Streaming {
                    id,
                    streaming: false,
                },
            ]
        );
    }
}
