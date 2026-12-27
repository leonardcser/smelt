//! Finds text in a transcript of which memory has only a part, so that a client
//! goes straight to the entry that shows it.

use crate::older::{Contents, OlderRecords, StoredRecords};
use crate::transcript_model::{
    search_text_may_show, transcript_search_text, Block, BlockHistory, BlockId, ToolState,
};
use protocol::feed::{Find, Found};
use smelt_store::SessionReader;
use std::ops::Range;

/// How much of the store one read takes.
const READ_BYTES: usize = 1024 * 1024;

/// A block as memory had it when the search began.
struct Held {
    id: BlockId,
    block: Block,
    tool: Option<ToolState>,
}

/// A search that may have to read the store.
pub struct FindRead {
    find: Find,
    older: OlderRecords<Held>,
    run: Vec<Held>,
}

impl BlockHistory {
    /// The next entry that may show what `find` looks for. The text of a block
    /// does not tell for sure what a client shows of it.
    pub fn find(&self, find: Find) -> FindRead {
        let held = |id| Held {
            id,
            block: self.block(id).expect("a resident block").clone(),
            tool: self.tool_state(id).cloned(),
        };
        let mut older = OlderRecords::of(self);
        older.hold(self, held);
        FindRead {
            find,
            older,
            run: self.blocks().iter().copied().map(held).collect(),
        }
    }
}

impl FindRead {
    /// `None` when the store can't be read now. `open` gives the store, and is
    /// called only if memory lacks something. The search ends early once it
    /// `is_over`.
    pub fn read(
        self,
        open: impl FnOnce() -> Option<SessionReader>,
        is_over: impl Fn() -> bool,
    ) -> Option<Found> {
        if self.older.count() == 0 {
            return self.search(None, &is_over).ok()?;
        }
        let search = |stored: &StoredRecords<'_, Held>| self.search(Some(stored), &is_over);
        self.older.read(open, search)
    }

    /// Goes through the entries, which count from the first record on. The run
    /// comes after the older records.
    fn search(
        &self,
        stored: Option<&StoredRecords<'_, Held>>,
        is_over: &impl Fn() -> bool,
    ) -> smelt_store::Result<Option<Found>> {
        let from = self.position(self.find.from, stored)?;
        let until = self.position(self.find.until, stored)?;
        let Some((from, until)) = from.zip(until) else {
            return Ok(Some(Found { entry: None }));
        };
        let run_start = self.older.count();
        let all = run_start + self.run.len();
        let included = usize::from(self.find.included);
        let parts = match self.find.backward {
            false if until > from => [from + 1 - included..until + 1, 0..0],
            false => [from + 1 - included..all, 0..until + 1],
            true if until < from => [until..from + included, 0..0],
            true => [0..from + included, until..all],
        };
        for part in parts {
            let older = part.start..part.end.min(run_start);
            let run = part.start.max(run_start)..part.end;
            let found = match self.find.backward {
                false => match self.search_store(stored, older, is_over)? {
                    Some(None) => Some(self.search_run(run)),
                    found => found,
                },
                true => match self.search_run(run) {
                    None => self.search_store(stored, older, is_over)?,
                    found => Some(found),
                },
            };
            match found {
                None => return Ok(None),
                Some(None) => {}
                Some(entry) => {
                    let entry = entry.map(BlockId::get);
                    return Ok(Some(Found { entry }));
                }
            }
        }
        Ok(Some(Found { entry: None }))
    }

    /// Where entry `id` is.
    fn position(
        &self,
        id: u64,
        stored: Option<&StoredRecords<'_, Held>>,
    ) -> smelt_store::Result<Option<usize>> {
        let in_run = self.run.iter().position(|held| held.id.get() == id);
        if let Some(at) = in_run {
            return Ok(Some(self.older.count() + at));
        }
        let record = stored.map(|stored| stored.record_of(id)).transpose()?;
        Ok(record
            .flatten()
            .filter(|record| *record < self.older.count()))
    }

    fn search_run(&self, part: Range<usize>) -> Option<BlockId> {
        if part.is_empty() {
            return None;
        }
        let run_start = self.older.count();
        let part = &self.run[part.start - run_start..part.end - run_start];
        let shows = |held: &&Held| self.may_show(&held.block, held.tool.as_ref());
        let found = match self.find.backward {
            true => part.iter().rfind(shows),
            false => part.iter().find(shows),
        };
        found.map(|held| held.id)
    }

    /// `None` when the store lacks some of the records `part`, or the search is
    /// over.
    fn search_store(
        &self,
        stored: Option<&StoredRecords<'_, Held>>,
        mut part: Range<usize>,
        is_over: &impl Fn() -> bool,
    ) -> smelt_store::Result<Option<Option<BlockId>>> {
        let Some(stored) = stored else {
            return Ok(Some(None));
        };
        while !part.is_empty() {
            let left = part.len();
            for older in stored.records(part.clone(), self.find.backward, READ_BYTES)? {
                let Some(older) = older else {
                    return Ok(None);
                };
                match self.find.backward {
                    true => part.end = older.record,
                    false => part.start = older.record + 1,
                }
                let (id, shows) = match &older.contents {
                    Contents::Held(held) => {
                        (held.id, self.may_show(&held.block, held.tool.as_ref()))
                    }
                    Contents::Stored(row) => {
                        let record = &row.record;
                        let tool = record.tool_state.as_ref();
                        (row.block_id, self.may_show(&record.block, tool))
                    }
                };
                if shows {
                    return Ok(Some(Some(id)));
                }
            }
            if part.len() == left || is_over() {
                return Ok(None);
            }
        }
        Ok(Some(None))
    }

    fn may_show(&self, block: &Block, tool: Option<&ToolState>) -> bool {
        transcript_search_text(block, tool)
            .is_none_or(|text| search_text_may_show(&text, &self.find.text))
    }
}
