//! The transcript as a client has it.

use super::page::PROMPT_KIND;
use super::Contents;
use crate::transcript_content::{SharedContentSlice, TranscriptContent};
use crate::transcript_model::{
    Block, BlockHistory, BlockId, BlockOrigin, ContentChannel, ToolState,
};
use protocol::feed::{Desync, Earlier, Entry, EntryChange, Page, Prompt, Update, Wanted};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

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
    /// The entries at the end of the history that the session does not know yet.
    sent: Vec<BlockId>,
}

/// The entries that a client adds itself have IDs from here on, which no session
/// reaches.
const SENT_IDS: u64 = 1 << 62;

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

    /// Whether anything arrived yet.
    pub fn has_started(&self) -> bool {
        self.started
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

    /// Makes `blocks` the ones that the user sent and no update brought yet. Each
    /// has a number that stays the same. They end the transcript, so they only
    /// show while its end does, and until the next update arrives.
    pub fn show_sent(
        &mut self,
        history: &mut BlockHistory,
        blocks: impl IntoIterator<Item = (u64, Block)>,
    ) {
        let blocks = blocks.into_iter().filter(|_| self.started && self.end);
        let blocks = blocks.map(|(number, block)| (BlockId::new(SENT_IDS + number), block));
        let blocks = blocks.collect::<Vec<_>>();
        if self.sent.iter().eq(blocks.iter().map(|(id, _)| id)) {
            return;
        }
        self.hide_sent(history);
        for (id, block) in blocks {
            let streaming = matches!(block, Block::Exec { .. });
            let after = history.last_transcript_block_id();
            history.insert_copy(id, after, block, Some(BlockOrigin::Accepted));
            history.set_streaming(id, streaming);
            self.sent.push(id);
        }
    }

    fn hide_sent(&mut self, history: &mut BlockHistory) {
        for id in self.sent.drain(..) {
            history.remove_block(id);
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
        self.hide_sent(history);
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
        let gone = page.is_gone();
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
