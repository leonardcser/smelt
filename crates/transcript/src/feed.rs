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
use protocol::feed::{
    Desync, Earlier, Entry, EntryChange, Page, Place, Prompt, TranscriptUpdate, Update, Wanted,
};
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
    /// [`PageEntries::read`].
    pub fn page(&self, wanted: Wanted, bytes: usize) -> PageEntries {
        let half = bytes / 2;
        let around = |id, spot| (id, spot, half, bytes - half);
        let (named, spot, before, after) = match wanted {
            Wanted::Before(Earlier { before: id, .. }) => {
                (Some(id), self.spot_before(BlockId::new(id)), bytes, 0)
            }
            Wanted::After { after: id } => (Some(id), self.spot_after(BlockId::new(id)), 0, bytes),
            Wanted::At { at } => match at {
                Place::Start => (None, Some(self.spot_behind(0)), 0, bytes),
                Place::End => (None, Some(Spot::Run(self.blocks().len())), bytes, 0),
                Place::Entry(id) => around(Some(id), self.spot_before(BlockId::new(id))),
                Place::Record(records) => {
                    let records = usize::try_from(records).unwrap_or(usize::MAX);
                    around(None, Some(self.spot_behind(records)))
                }
            },
        };
        let run_start = self.first_record();
        let mut saved = self
            .resident_records()
            .skip_while(|(at, _)| *at < run_start);
        let mut page = PageEntries {
            wanted,
            named: named.filter(|_| spot.is_none() && run_start > 0),
            first: None,
            entries: VecDeque::new(),
            before,
            after,
            next: run_start,
            end: false,
            prompt: None,
            prompt_known: matches!(wanted, Wanted::After { .. }),
            run_start,
            run: Vec::new(),
            run_complete: false,
            pinned: Vec::new(),
            stored: self.stored_layout().is_some(),
            known: saved.find(|(_, id)| !self.is_unsaved(*id)),
        };
        if let Some(spot) = spot {
            self.fill_before(&mut page, spot);
            self.fill_after(&mut page, spot);
        }
        if page.needs_store() {
            page.pinned = self
                .resident_records()
                .take_while(|(record, _)| *record < run_start)
                .map(|(record, id)| (record, self.entry(id), self.prompt(id)))
                .collect();
            let mut bytes = page.after;
            let mut run = self.blocks().iter();
            page.run = std::iter::from_fn(|| {
                let id = *run.as_slice().first().filter(|_| bytes > 0)?;
                run.next();
                let size = self.entry_bytes(id);
                bytes = bytes.saturating_sub(size.max(1));
                Some((self.entry(id), size))
            })
            .collect();
            page.run_complete = run.as_slice().is_empty();
        }
        page
    }

    fn spot_before(&self, id: BlockId) -> Option<Spot> {
        let run = self.position(id).map(Spot::Run);
        run.or_else(|| Some(self.spot_behind(self.record_index(id)?)))
    }

    fn spot_after(&self, id: BlockId) -> Option<Spot> {
        let run = self.position(id).map(|position| Spot::Run(position + 1));
        run.or_else(|| Some(self.spot_behind(self.record_index(id)? + 1)))
    }

    /// Right behind the first `records` records, or behind the last one.
    fn spot_behind(&self, records: usize) -> Spot {
        let run_start = self.first_record();
        if records < run_start {
            return Spot::Record(records);
        }
        let last = records.min(self.record_count()).checked_sub(1);
        let last = last.filter(|last| *last >= run_start);
        let position = last.and_then(|last| self.position(self.block_at_record(last)?));
        Spot::Run(position.map_or(0, |position| position + 1))
    }

    /// Adds what memory has right before `spot`, newest first, and the message
    /// before that.
    fn fill_before(&self, page: &mut PageEntries, spot: Spot) {
        let (mut run, mut first) = match spot {
            Spot::Run(position) => (&self.blocks()[..position], self.record_at(position)),
            Spot::Record(record) => (&[][..], record),
        };
        if !matches!(page.wanted, Wanted::After { .. }) {
            while let Some((&id, older)) = run.split_last() {
                // What is never saved shows in no count, so it can't stay out alone.
                if page.before == 0 && first > 0 {
                    break;
                }
                page.push_front(self.entry(id), self.entry_bytes(id));
                first -= usize::from(self.is_persisted(id));
                run = older;
            }
            while let Some(id) = first
                .checked_sub(1)
                .filter(|_| page.before > 0)
                .and_then(|record| self.block_at_record(record))
            {
                page.push_front(self.entry(id), self.entry_bytes(id));
                first -= 1;
            }
        }
        page.first = Some(first);
        if page.prompt_known || page.lacks_before() {
            return;
        }
        let run = run.iter().rev().copied();
        page.prompt = run.clone().find_map(|id| self.prompt(id));
        let mut older = first.min(page.run_start);
        while page.prompt.is_none() {
            let Some(id) = older
                .checked_sub(1)
                .and_then(|record| self.block_at_record(record))
            else {
                break;
            };
            page.prompt = self.prompt(id);
            older -= 1;
        }
        page.prompt_known = page.prompt.is_some() || older == 0;
    }

    /// Adds what memory has from `spot` on.
    fn fill_after(&self, page: &mut PageEntries, spot: Spot) {
        let mut run = match spot {
            Spot::Run(position) => &self.blocks()[position..],
            Spot::Record(record) => {
                page.next = record;
                self.blocks()
            }
        };
        while page.lacks_after() {
            let Some(id) = self.block_at_record(page.next) else {
                return;
            };
            page.push_back(self.entry(id), self.entry_bytes(id));
            page.next += 1;
        }
        while let Some((&id, newer)) = run.split_first().filter(|_| page.after > 0) {
            page.push_back(self.entry(id), self.entry_bytes(id));
            run = newer;
        }
        page.end = page.next == page.run_start && run.is_empty();
    }

    /// Block `id` as the message of the user that it is.
    fn prompt(&self, id: BlockId) -> Option<Prompt> {
        let said = self.block_kind(id) == Some(PROMPT_KIND);
        said.then(|| prompt(id.get(), self.first_line(id)?))
            .flatten()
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

/// Keeps a [`BlockHistory`] equal to a part of the one of a session that it
/// follows: some entries that follow each other. At first those are the latest.
/// A [`Page`] adds more at either end, or moves to another place.
#[derive(Debug, Default)]
pub struct Replica {
    /// Whether an update arrived since it last had to start over.
    started: bool,
    /// Saved entries of the whole transcript.
    records: u64,
    /// Saved entries before the known ones.
    first: u64,
    /// Whether the known entries go on to the end of the transcript.
    end: bool,
    /// The last message of the user before the known entries.
    prompt: Option<Prompt>,
    /// Whether the session told `prompt`, or that there is none.
    prompt_known: bool,
    /// The calls that run, with how long each ran by when the session said so.
    running: HashMap<BlockId, (Duration, Instant)>,
}

impl Replica {
    /// Saved entries of the whole transcript.
    pub fn records(&self) -> u64 {
        self.records
    }

    /// Saved entries before the first one in the history.
    pub fn earlier(&self) -> u64 {
        self.first
    }

    /// Whether the history goes on to the end of the transcript.
    pub fn has_end(&self) -> bool {
        self.end
    }

    /// The last message of the user before the first entry in the history.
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
        (self.first > 0).then_some(first.get())
    }

    /// The entry to ask for more after, unless the transcript ends with it.
    pub fn latest(&self, history: &BlockHistory) -> Option<u64> {
        let last = history.blocks().last()?;
        (!self.end).then_some(last.get())
    }

    /// Forgets entries at both ends of `history` until it holds no more than
    /// `most` bytes, but at least `least`: an entry stays if less would be left
    /// without it. The entries from `first` to `last` stay too. A page brings the
    /// others back.
    pub fn trim(
        &mut self,
        history: &mut BlockHistory,
        (first, last): (BlockId, BlockId),
        (least, most): (usize, usize),
    ) {
        let known = history
            .resident_blocks()
            .map(|(_, id, saved)| (id, saved, history.entry_bytes(id)))
            .collect::<Vec<_>>();
        let size = |entries: &[(BlockId, bool, usize)]| {
            entries.iter().map(|(_, _, bytes)| bytes).sum::<usize>()
        };
        let mut held = size(&known);
        if held <= most {
            return;
        }
        let position = |wanted| known.iter().position(|(id, ..)| *id == wanted);
        let Some((first, last)) = position(first).zip(position(last)) else {
            return;
        };
        let (mut start, mut end) = (0, known.len());
        let (mut above, mut below) = (size(&known[..first]), size(&known[last + 1..]));
        while held > most && (start < first || end > last + 1) {
            let from_start = start < first && (above >= below || end == last + 1);
            let (_, _, bytes) = known[if from_start { start } else { end - 1 }];
            if held - bytes < least {
                break;
            }
            held -= bytes;
            if from_start {
                start += 1;
                above -= bytes;
            } else {
                end -= 1;
                below -= bytes;
            }
        }
        let saved = known[..start].iter().filter(|(_, saved, _)| *saved).count();
        // Only the count of saved entries tells that some come before.
        if self.first + saved as u64 > 0 {
            let dropped = known[..start].iter().rev();
            if let Some(prompt) = dropped.clone().find_map(|(id, ..)| history.prompt(*id)) {
                self.prompt = Some(prompt);
                self.prompt_known = true;
            }
            dropped.for_each(|(id, ..)| history.remove_block(*id));
            self.first += saved as u64;
        }
        if end < known.len() {
            self.end = false;
            let dropped = known[end..].iter().rev();
            dropped.for_each(|(id, ..)| history.remove_block(*id));
        }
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
        let changes = update.transcript.iter().flat_map(|it| &it.changes);
        let changed = changes.filter_map(|change| match change {
            EntryChange::Insert { entry, .. } | EntryChange::Put { entry } => Some(entry),
            _ => None,
        });
        let paged = update.page.iter().flat_map(|page| &page.entries);
        for entry in changed.chain(paged).filter(|entry| entry.tool.is_some()) {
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
                end: true,
                ..Self::default()
            };
        } else if !self.started {
            return Err(Desync::new("nothing is known yet"));
        }
        if let Some(transcript) = &update.transcript {
            let complete = self.first == 0 && self.end;
            for change in &transcript.changes {
                if let EntryChange::Remove { id } = change {
                    let removed = self.prompt.take_if(|prompt| prompt.id == *id);
                    self.prompt_known &= removed.is_none();
                }
                self.apply_change(history, change)?;
            }
            self.records = transcript.records;
            self.count(history);
            if history.is_empty() && !complete && !update.reset {
                return Err(Desync::new("no known entry is left"));
            }
        }
        if let Some(page) = &update.page {
            self.apply_page(history, page)?;
            self.count(history);
        }
        Ok(())
    }

    /// Brings `first` up to date.
    fn count(&mut self, history: &BlockHistory) {
        let others = self.records.saturating_sub(history.record_count() as u64);
        // While entries after the known ones are missing too, changes to others
        // do not tell their place. They are most likely at the end, and the next
        // page tells.
        self.first = match self.end {
            true => others,
            false => self.first.min(others),
        };
    }

    fn apply_page(&mut self, history: &mut BlockHistory, page: &Page) -> Result<(), Desync> {
        let gone = page.first.is_none() && page.entries.is_empty();
        let mut after = None;
        let mut known_records = 0;
        match page.wanted {
            Wanted::Before(Earlier { before, .. }) => {
                let first = history.resident_blocks().next();
                if first.is_none_or(|(_, id, _)| id.get() != before) {
                    return Ok(());
                }
            }
            Wanted::After { after: known } => {
                let last = history.blocks().last().copied();
                if self.end || last.is_none_or(|id| id.get() != known) {
                    return Ok(());
                }
                after = last;
                known_records = history.record_count() as u64;
            }
            // What the client has stays when there is nothing to move to.
            Wanted::At { .. } if gone => return Ok(()),
            Wanted::At { .. } => {
                history.clear();
                self.running.clear();
            }
        }
        if gone {
            return Err(Desync::new("the session lacks a known entry"));
        }
        for entry in &page.entries {
            insert(history, after, entry)?;
            after = Some(BlockId::new(entry.id));
        }
        if !matches!(page.wanted, Wanted::Before(_)) {
            self.end = page.end;
        }
        if let Some(first) = page.first {
            self.first = first.saturating_sub(known_records);
        }
        if !matches!(page.wanted, Wanted::After { .. }) {
            self.prompt.clone_from(&page.prompt);
            self.prompt_known = true;
        }
        Ok(())
    }

    fn apply_change(
        &mut self,
        history: &mut BlockHistory,
        change: &EntryChange,
    ) -> Result<(), Desync> {
        match change {
            EntryChange::Remove { id } => history.remove_block(BlockId::new(*id)),
            EntryChange::Insert { after, entry } => {
                let after = after.map(BlockId::new);
                let placed = match after {
                    Some(after) => history.contains(after),
                    None => self.first == 0,
                };
                if placed {
                    insert(history, after, entry)?;
                } else if history.is_empty() || (self.first == 0 && self.end) {
                    let id = entry.id;
                    return Err(Desync::new(format!("entry {id} follows an unknown one")));
                } else if self.end && entry.kind == PROMPT_KIND {
                    // It comes before the known entries.
                    self.prompt_known = false;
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
}

/// How long the call `id` ran as `history` has it, while its time goes on.
fn runs(history: &BlockHistory, id: BlockId) -> Option<Duration> {
    let state = history.tool_state(id)?;
    let elapsed = state.elapsed.unwrap_or_default();
    state.elapsed_active.then_some(elapsed)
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

/// A place between two entries.
#[derive(Clone, Copy)]
enum Spot {
    /// Before this position of [`BlockHistory::blocks`], or after the last one.
    Run(usize),
    /// Before this record, which comes before all of those.
    Record(usize),
}

/// A page of entries, of which some may have to come from the store.
///
/// Memory has every entry from some record on, the run. Before that there are
/// only records, of which memory has a few.
pub struct PageEntries {
    wanted: Wanted,
    /// The wanted entry, while only the store may know where it is.
    named: Option<u64>,
    /// Records before `entries`. `None` until the place of the page is known.
    first: Option<usize>,
    entries: VecDeque<Entry>,
    /// How much more may come before `entries`, and after them.
    before: usize,
    after: usize,
    /// The record that comes after `entries`, up to `run_start`.
    next: usize,
    /// Whether the transcript ends with `entries`.
    end: bool,
    prompt: Option<Prompt>,
    prompt_known: bool,
    /// The first record of the run.
    run_start: usize,
    /// The first entries of the run with their sizes, as many as may be needed.
    run: Vec<(Entry, usize)>,
    /// Whether `run` has all of them.
    run_complete: bool,
    /// The records before the run that memory has. The store may lack them or
    /// hold an older version.
    pinned: Vec<(usize, Entry, Option<Prompt>)>,
    /// Whether the store numbers records as memory does.
    stored: bool,
    /// A record of the run that the store has, with its block.
    known: Option<(usize, BlockId)>,
}

impl PageEntries {
    fn lacks_before(&self) -> bool {
        self.before > 0 && self.first != Some(0)
    }

    /// Whether records before the run are missing after `entries`.
    fn lacks_after(&self) -> bool {
        self.after > 0 && self.next < self.run_start
    }

    fn needs_store(&self) -> bool {
        match self.first {
            Some(_) => self.lacks_before() || self.lacks_after() || !self.prompt_known,
            None => self.named.is_some(),
        }
    }

    fn push_front(&mut self, entry: Entry, bytes: usize) {
        let through = match self.wanted {
            Wanted::Before(earlier) => earlier.through,
            _ => None,
        };
        self.before = match through == Some(entry.id) {
            true => 0,
            false => self.before.saturating_sub(bytes.max(1)),
        };
        self.entries.push_front(entry);
    }

    fn push_back(&mut self, entry: Entry, bytes: usize) {
        self.after = self.after.saturating_sub(bytes.max(1));
        self.entries.push_back(entry);
    }

    /// The page. `None` when it can't be read now. `open` gives the store, and is
    /// called only if memory lacks something.
    pub fn read(
        mut self,
        open: impl FnOnce() -> Option<smelt_store::SessionReader>,
    ) -> Option<Page> {
        if self.needs_store() {
            let reader = self.stored.then(open).flatten()?;
            reader
                .read_snapshot(|reader| self.read_stored(reader))
                .ok()??;
        }
        Some(Page {
            wanted: self.wanted,
            entries: self.entries.into(),
            first: self.first.map(|first| first as u64),
            end: self.end,
            prompt: self.prompt,
        })
    }

    /// `None` when the store is no longer as memory was.
    fn read_stored(
        &mut self,
        reader: &smelt_store::SessionReader,
    ) -> smelt_store::Result<Option<()>> {
        if let Some((record, block)) = self.known {
            if reader.transcript_block_idx_at_record(record)? != Some(block.get()) {
                return Ok(None);
            }
        }
        if let Some(named) = self.named {
            let Some(record) = reader.transcript_record_index_for_block_idx(named)? else {
                return Ok(Some(()));
            };
            let place = record + usize::from(matches!(self.wanted, Wanted::After { .. }));
            if place > self.run_start {
                return Ok(None);
            }
            (self.first, self.next) = (Some(place), place);
        }
        let Some(mut first) = self.first else {
            return Ok(Some(()));
        };
        if self.lacks_before() {
            let rows = reader.transcript_before(first, self.before)?;
            for row in rows.into_iter().rev() {
                if self.before == 0 {
                    break;
                }
                first -= 1;
                let Some((entry, bytes)) = self.stored_entry(first, row) else {
                    return Ok(None);
                };
                self.push_front(entry, bytes);
            }
            self.first = Some(first);
        }
        if self.after > 0 && !self.end && !self.read_after(reader)? {
            return Ok(None);
        }
        if !self.prompt_known {
            self.prompt = self.stored_prompt(reader, first)?;
        }
        Ok(Some(()))
    }

    /// Adds the records up to the run, then those of the run. False when the store
    /// lacks some.
    fn read_after(&mut self, reader: &smelt_store::SessionReader) -> smelt_store::Result<bool> {
        if self.lacks_after() {
            let rows = reader.transcript_from(self.next, self.after)?;
            for row in rows.into_iter().take(self.run_start - self.next) {
                let Some((entry, bytes)) = self.stored_entry(self.next, row) else {
                    return Ok(false);
                };
                self.push_back(entry, bytes);
                self.next += 1;
            }
            if self.lacks_after() {
                return Ok(false);
            }
        }
        if self.next == self.run_start {
            let mut run = std::mem::take(&mut self.run).into_iter();
            while self.after > 0 {
                let Some((entry, bytes)) = run.next() else {
                    break;
                };
                self.push_back(entry, bytes);
            }
            self.end = self.run_complete && run.as_slice().is_empty();
        }
        Ok(true)
    }

    /// The entry of `row`, which holds `record`, and its size. `None` if it can't
    /// be read.
    fn stored_entry(
        &self,
        record: usize,
        row: smelt_store::StoredTranscriptBlock,
    ) -> Option<(Entry, usize)> {
        let bytes = row.bytes();
        let pinned = self.pinned.binary_search_by_key(&record, |(at, ..)| *at);
        if let Ok(at) = pinned {
            return Some((self.pinned[at].1.clone(), bytes));
        }
        let TranscriptBlockRecordWithId { block_id, record } = row.try_into().ok()?;
        let tool = record.tool_state.as_ref();
        Some((entry(block_id, &record.block, record.origin, tool), bytes))
    }

    /// The last message of the user before the record `end`, which is not in the
    /// run.
    fn stored_prompt(
        &self,
        reader: &smelt_store::SessionReader,
        end: usize,
    ) -> smelt_store::Result<Option<Prompt>> {
        let pinned = self.pinned.iter().filter(|(record, ..)| *record < end);
        let pinned = pinned
            .rev()
            .find_map(|(record, _, prompt)| Some((*record, prompt.clone()?)));
        let stored = reader.last_record_before(PROMPT_KIND, end)?;
        let stored = stored
            .and_then(|(record, block, first_line)| Some((record, prompt(block, first_line)?)));
        // Memory may hold a newer version.
        Ok(match (pinned, stored) {
            (Some((at, pinned)), Some((record, _))) if at >= record => Some(pinned),
            (pinned, stored) => stored.or(pinned).map(|(_, prompt)| prompt),
        })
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

        /// Brings the entries `wanted` too, if memory has them.
        fn update(&self, cursor: Option<&Cursor>, wanted: Option<Wanted>, bytes: usize) -> Update {
            let history = &self.transcript.history;
            let changes =
                cursor.and_then(|cursor| history.entry_changes(cursor.0.parse().unwrap()));
            let reset = changes.is_none();
            let transcript = changes.unwrap_or_else(|| history.latest_entries(bytes));
            let (wanted, bytes) = match transcript.changes.first() {
                Some(EntryChange::Insert { entry, .. }) if reset => {
                    (Some(Wanted::before(entry.id)), 0)
                }
                _ => (wanted.filter(|_| !reset), bytes),
            };
            let page = wanted.map(|wanted| history.page(wanted, bytes));
            Update {
                cursor: Cursor(history.change_revision().to_string()),
                reset,
                transcript: Some(transcript),
                page: page.and_then(|page| page.read(|| None)).map(Box::new),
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
        let (mut pages, mut prompts, mut emptied) = (0, 0, 0);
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
                        let before = before.map(Wanted::before);
                        let update = conversation.update(mirror.cursor(), before, bytes);
                        updates += 1;
                        pages += usize::from(!update.reset && update.page.is_some());
                        resets += usize::from(update.reset);
                        let sent = serde_json::to_string(&update).unwrap();
                        let update: Update = serde_json::from_str(&sent).unwrap();
                        let context = format!("seed {seed}, step {step}");
                        let applied = replica.apply(&mut copy, &update, Instant::now());
                        let same = mirror.apply(update);
                        assert_eq!(applied.is_err(), same.is_err(), "{context}");
                        if let Err(error) = applied {
                            // It lost every entry that it had.
                            assert!(copy.is_empty(), "{context}: {error}");
                            emptied += 1;
                            continue;
                        }
                        assert_same_entries(&entries(&copy), mirror.entries(), &context);
                        let told = &conversation.transcript.history;
                        assert_same_arguments(&copy, told, &context);
                        assert_eq!(replica.earlier(), mirror.earlier(), "{context}");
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
            if mirror.apply(update).is_err() {
                let update = conversation.update(None, None, bytes);
                mirror.apply(update).unwrap();
            }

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
        assert!(emptied * 50 < updates, "{emptied} of {updates} emptied");
        assert!(
            pages > 100 && prompts > 100,
            "{pages} pages, {prompts} prompts"
        );
    }

    #[test]
    fn a_copy_that_moves_around_holds_entries_that_follow_each_other() {
        let (mut moves, mut away, mut starts_over) = (0, 0, 0);
        let (mut trims, mut prompts) = (0, 0);
        for seed in 1..=300 {
            let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ seed);
            let mut conversation = Conversation::new();
            let (mut replica, mut copy) = (Replica::default(), BlockHistory::default());
            let mut cursor = None;
            for step in 0..400 {
                conversation.step(&mut random);
                if random.below(2) == 0 {
                    continue;
                }
                let told = &conversation.transcript.history;
                let known = told.resident_blocks().map(|(_, id, _)| id.get());
                let known = known.collect::<Vec<_>>();
                let wanted = match random.below(12) {
                    0 => replica.earliest(&copy).map(Wanted::before),
                    1..=3 => replica.latest(&copy).map(|after| Wanted::After { after }),
                    4 if !known.is_empty() => {
                        let id = known[random.below(known.len() as u64) as usize];
                        let at = Place::Entry(id);
                        Some(Wanted::At { at })
                    }
                    5 => {
                        let at = Place::Record(random.below(told.record_count() as u64 + 2));
                        Some(Wanted::At { at })
                    }
                    6 => Some(Wanted::At { at: Place::Start }),
                    7 => Some(Wanted::At { at: Place::End }),
                    _ => None,
                };
                let bytes = random.below(3_000) as usize + 2;
                let update = conversation.update(cursor.as_ref(), wanted, bytes);
                moves += usize::from(!update.reset && update.page.is_some());
                let context = format!("seed {seed}, step {step}, {wanted:?}");
                let applied = replica.apply(&mut copy, &update, Instant::now());
                cursor = applied.is_ok().then_some(update.cursor);
                if applied.is_err() {
                    // Unless it lost every entry that it had.
                    starts_over += usize::from(!copy.is_empty());
                    continue;
                }
                if random.below(3) == 0 && !copy.is_empty() {
                    let ids = copy.resident_blocks().map(|(_, id, _)| id);
                    let ids = ids.collect::<Vec<_>>();
                    let first = random.below(ids.len() as u64) as usize;
                    let last = first + random.below((ids.len() - first) as u64) as usize;
                    let most = random.below(3_000) as usize;
                    let least = random.below(most as u64 + 1) as usize;
                    let held = copy.resident_retained_bytes();
                    replica.trim(&mut copy, (ids[first], ids[last]), (least, most));
                    let shown = ids[first..=last].iter();
                    assert!(shown.clone().all(|id| copy.contains(*id)), "{context}");
                    let left = copy.resident_retained_bytes();
                    assert!(left == held || left >= least, "{context}");
                    trims += usize::from(left < held);
                }
                assert!(copy.residence_is_consistent(), "{context}");
                away += usize::from(!replica.has_end());

                // The entries that memory still has on both sides are the same.
                let (theirs, ours) = (entries(told), entries(&copy));
                let shared = |entries: &[Entry], others: &[Entry]| {
                    let others = others.iter().map(|entry| entry.id).collect::<HashSet<_>>();
                    let entries = entries.iter().filter(|entry| others.contains(&entry.id));
                    entries.cloned().collect::<Vec<_>>()
                };
                assert_same_entries(&shared(&ours, &theirs), &shared(&theirs, &ours), &context);
                let place = |id| known.iter().position(|known| *known == id);
                let places = ours.iter().filter_map(|entry| place(entry.id));
                let places = places.collect::<Vec<_>>();
                if told.first_record() == 0 {
                    assert!(
                        places.windows(2).all(|pair| pair[0] + 1 == pair[1]),
                        "{context}: {places:?}"
                    );
                    assert_eq!(places.len(), ours.len(), "{context}");
                    if replica.has_end() && replica.prompt_known() && !places.is_empty() {
                        let above = known[..places[0]].iter().rev();
                        let above = above.map(|id| BlockId::new(*id));
                        let above = above.filter_map(|id| told.prompt(id)).next();
                        assert_eq!(replica.prompt(), above.as_ref(), "{context}");
                        prompts += usize::from(above.is_some());
                    }
                }
                let last = ours.last().map(|entry| entry.id);
                if replica.has_end() && !told.blocks().is_empty() {
                    assert_eq!(last, known.last().copied(), "{context}");
                }
                // Away from the end, only a page tells how many come before. One
                // after an entry that is no longer the last does not apply.
                let same = update.transcript.is_none_or(|it| it.changes.is_empty());
                let paged = update.page.is_some_and(|page| match page.wanted {
                    Wanted::After { .. } => same,
                    wanted => matches!(wanted, Wanted::At { .. }),
                });
                if paged || replica.has_end() {
                    let first = ours.iter().find(|entry| entry.saved);
                    let first = first.and_then(|entry| told.record_index(BlockId::new(entry.id)));
                    if let Some(first) = first {
                        assert_eq!(replica.earlier(), first as u64, "{context}");
                    }
                }
            }
        }
        assert!(
            moves > 1_000 && away > 1_000 && starts_over < 10,
            "{moves} moves, {away} away from the end, {starts_over} started over"
        );
        assert!(
            trims > 1_000 && prompts > 1_000,
            "{trims} trims, {prompts} prompts"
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
                // Or it lost every entry that it had.
                starts_over += usize::from(applied.is_err() && !copy.is_empty());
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
