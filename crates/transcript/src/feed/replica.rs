//! The transcript as a client has it.

use super::Contents;
use crate::transcript_content::{SharedContentSlice, TranscriptContent};
use crate::transcript_model::{
    Block, BlockHistory, BlockId, BlockOrigin, ContentChannel, ToolState,
};
use protocol::feed::{Desync, Entry, EntryChange, Extent, Held, Join, Page, Prompt, Update};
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
    extent: Extent,
    /// The calls that run, with how long each ran by when the session said so.
    running: HashMap<BlockId, (Duration, Instant)>,
}

/// How many entries at each end of a history can leave it.
#[derive(Clone, Copy, Debug)]
pub struct Spare {
    front: usize,
    back: usize,
}

impl Replica {
    /// Saved entries of the whole transcript.
    pub fn records(&self) -> u64 {
        self.extent.records()
    }

    /// Saved entries before the first one in the history.
    pub fn earlier(&self) -> u64 {
        self.extent.earlier()
    }

    /// Whether the history goes on to the end of the transcript.
    pub fn has_end(&self) -> bool {
        self.extent.has_end()
    }

    /// Whether anything arrived yet.
    pub fn has_started(&self) -> bool {
        self.started
    }

    /// The last message of the user before the first entry in the history.
    pub fn prompt(&self) -> Option<&Prompt> {
        self.extent.prompt()
    }

    /// Whether [`Self::prompt`] is up to date. If not, a page of earlier entries
    /// brings it.
    pub fn prompt_known(&self) -> bool {
        self.extent.prompt_known()
    }

    /// The entry to ask for more before, while there are any.
    pub fn earliest(&self, history: &BlockHistory) -> Option<u64> {
        let first = history.resident_blocks().next()?.1;
        (self.earlier() > 0).then_some(first.get())
    }

    /// The entry to ask for more after, unless the transcript ends with it.
    pub fn latest(&self, history: &BlockHistory) -> Option<u64> {
        let last = history.blocks().last()?;
        (!self.has_end()).then_some(last.get())
    }

    /// The entries of `history` to forget so that about `least` bytes stay, but
    /// never fewer. They are the ones furthest from those between `first` and
    /// `last`, which stay too. `None` if all have to stay.
    pub fn spare(
        &self,
        history: &BlockHistory,
        (first, last): (BlockId, BlockId),
        least: usize,
    ) -> Option<Spare> {
        let known = history
            .resident_blocks()
            .map(|(_, id, saved)| (id, saved, history.entry_bytes(id)))
            .collect::<Vec<_>>();
        let size = |entries: &[(BlockId, bool, usize)]| {
            entries.iter().map(|(_, _, bytes)| bytes).sum::<usize>()
        };
        let position = |wanted| known.iter().position(|(id, ..)| *id == wanted);
        let (first, last) = position(first).zip(position(last))?;
        let mut held = size(&known);
        let (mut start, mut end) = (0, known.len());
        let (mut above, mut below) = (size(&known[..first]), size(&known[last + 1..]));
        while start < first || end > last + 1 {
            let from_start = start < first && (above >= below || end == last + 1);
            let (_, _, bytes) = known[if from_start { start } else { end - 1 }];
            if held < least + bytes {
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
        // Only the count of saved entries tells that some come before.
        if self.earlier() == 0 && !known[..start].iter().any(|(_, saved, _)| *saved) {
            start = 0;
        }
        let back = known.len() - end;
        (start > 0 || back > 0).then_some(Spare { front: start, back })
    }

    /// Drops the entries `spare` from `history`. A page brings them back.
    pub fn forget(&mut self, history: &mut BlockHistory, spare: Spare) {
        let known = history.resident_blocks().map(|(_, id, saved)| (id, saved));
        let known = known.collect::<Vec<_>>();
        let (front, rest) = known.split_at(spare.front);
        if !front.is_empty() {
            let prompt = front.iter().rev().find_map(|(id, _)| history.prompt(*id));
            let saved = front.iter().filter(|(_, saved)| *saved).count();
            self.extent.forget_front(saved as u64, prompt);
        }
        let back = &rest[rest.len() - spare.back..];
        if !back.is_empty() {
            self.extent.forget_back();
        }
        for (id, _) in front.iter().chain(back).rev() {
            history.remove_block(*id);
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
        let found = update.page.iter().filter_map(|page| page.found.as_ref());
        let paged = found.flat_map(|found| &found.entries);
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
                extent: Extent::start(),
                ..Self::default()
            };
        } else if !self.started {
            return Err(Desync::new("nothing is known yet"));
        }
        if let Some(transcript) = &update.transcript {
            let whole = self.extent.is_whole();
            for change in &transcript.changes {
                self.apply_change(history, change)?;
            }
            let held = history.record_count() as u64;
            self.extent.count(transcript.records, held);
            if history.is_empty() && !whole {
                return Err(Desync::new("no known entry is left"));
            }
        }
        if let Some(page) = &update.page {
            self.apply_page(history, page)?;
        }
        Ok(())
    }

    fn apply_page(&mut self, history: &mut BlockHistory, page: &Page) -> Result<(), Desync> {
        let first = history.resident_blocks().next().map(|(_, id, _)| id);
        let last = history.blocks().last().copied();
        let held = Held {
            ends: first
                .zip(last)
                .map(|(first, last)| (first.get(), last.get())),
            records: history.record_count() as u64,
        };
        let Some((join, found)) = self.extent.show(page, held)?.zip(page.found.as_ref()) else {
            return Ok(());
        };
        if join == Join::Replace {
            history.clear();
            self.running.clear();
        }
        let mut after = last.filter(|_| join == Join::Back);
        for entry in &found.entries {
            insert(history, after, entry)?;
            after = Some(BlockId::new(entry.id));
        }
        Ok(())
    }

    fn apply_change(
        &mut self,
        history: &mut BlockHistory,
        change: &EntryChange,
    ) -> Result<(), Desync> {
        match change {
            EntryChange::Remove { id } => {
                self.extent.removed(*id);
                history.remove_block(BlockId::new(*id));
            }
            EntryChange::Insert { after, entry } => {
                let has = |id| history.contains(BlockId::new(id));
                if self.extent.takes(*after, has, history.is_empty(), entry)? {
                    insert(history, after.map(BlockId::new), entry)?;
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
