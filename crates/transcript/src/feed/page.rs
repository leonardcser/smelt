//! The entries that a client asks for.

use super::entry;
use crate::older::{Contents, Older, OlderRecords, StoredRecords};
use crate::transcript_model::{BlockHistory, BlockId};
use protocol::feed::{
    Entries, Entry, Page, Place, Prompt, TranscriptUpdate, Update, Wanted, PROMPT_KIND,
};
use smelt_store::{Result, SessionReader};
use std::borrow::Borrow;
use std::collections::VecDeque;

/// About how much a page of entries holds.
pub const PAGE_BYTES: usize = 256 * 1024;

/// How long the text of a [`Prompt`] may get.
const PROMPT_BYTES: usize = 512;

/// `None` for a message without text.
fn prompt(id: u64, first_line: String) -> Option<Prompt> {
    let text = smelt_buffer::text::grapheme_prefix(&first_line, PROMPT_BYTES).to_owned();
    (!text.is_empty()).then_some(Prompt { id, text })
}

impl BlockHistory {
    /// The entries that `wanted` names, up to about `bytes` of them, as the
    /// session holds them now. What left memory is read from the store with
    /// [`PageEntries::read`].
    pub fn page(&self, wanted: Wanted, bytes: usize) -> PageEntries {
        let half = bytes / 2;
        let around = |id, spot| (id, spot, half, bytes - half);
        let (named, spot, before, after) = match wanted {
            Wanted::Before(id) => (Some(id), self.spot_before(BlockId::new(id)), bytes, 0),
            Wanted::After(id) => (Some(id), self.spot_after(BlockId::new(id)), 0, bytes),
            Wanted::At(at) => match at {
                Place::Start => (None, Some(self.spot_behind(0)), 0, bytes),
                Place::End => (None, Some(Spot::Run(self.blocks().len())), bytes, 0),
                Place::Entry(id) => around(Some(id), self.spot_before(BlockId::new(id))),
                Place::Record(records) => {
                    let records = usize::try_from(records).unwrap_or(usize::MAX);
                    around(None, Some(self.spot_behind(records)))
                }
            },
        };
        let mut older = OlderRecords::of(self);
        let run_start = older.count();
        let mut page = Partial {
            wanted,
            named: named.filter(|_| spot.is_none() && run_start > 0),
            first: None,
            entries: VecDeque::new(),
            before,
            after,
            next: run_start,
            end: false,
            prompt: None,
            prompt_known: matches!(wanted, Wanted::After(_)),
            run_start,
            run: Vec::new(),
            run_complete: false,
        };
        if let Some(spot) = spot {
            self.fill_before(&mut page, spot);
            self.fill_after(&mut page, spot);
        }
        if page.needs_store() {
            older.hold(self, |id| (self.entry(id), self.prompt(id)));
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
        PageEntries { page, older }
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
    fn fill_before(&self, page: &mut Partial, spot: Spot) {
        let (mut run, mut first) = match spot {
            Spot::Run(position) => (&self.blocks()[..position], self.record_at(position)),
            Spot::Record(record) => (&[][..], record),
        };
        if !matches!(page.wanted, Wanted::After(_)) {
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
    fn fill_after(&self, page: &mut Partial, spot: Spot) {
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
    pub(super) fn prompt(&self, id: BlockId) -> Option<Prompt> {
        let said = self.block_kind(id) == Some(PROMPT_KIND);
        said.then(|| prompt(id.get(), self.first_line(id)?))
            .flatten()
    }
}

/// A place between two entries.
#[derive(Clone, Copy)]
enum Spot {
    /// Before this position of [`BlockHistory::blocks`], or after the last one.
    Run(usize),
    /// Before this record, which comes before all of those.
    Record(usize),
}

/// An entry of a record, and the message of the user that it is.
type Held = (Entry, Option<Prompt>);

/// A page of entries, of which some may have to come from the store.
pub struct PageEntries {
    page: Partial,
    older: OlderRecords<Held>,
}

impl PageEntries {
    /// The page. `None` when it can't be read now. `open` gives the store, and is
    /// called only if memory lacks something.
    pub fn read<R: Borrow<SessionReader>>(self, open: impl FnOnce() -> Option<R>) -> Option<Page> {
        let Self { mut page, older } = self;
        if page.needs_store() {
            older.read(open, |stored| page.read_stored(stored))?;
        }
        Some(Page {
            wanted: page.wanted,
            found: page.first.map(|first| Entries {
                entries: page.entries.into(),
                first: first as u64,
                end: page.end,
                prompt: page.prompt,
            }),
        })
    }
}

/// The entries `wanted` of a saved transcript that no session tells about, up to
/// about `bytes` of them, as an update for a [`Replica`](super::Replica). `None`
/// when they can't be read.
pub fn saved_page(reader: &SessionReader, wanted: Wanted, bytes: usize) -> Option<Update> {
    let records = reader.head().ok()?.transcript_record_count;
    let saved = BlockHistory::from_stored(records.as_usize(), Vec::new()).ok()?;
    let page = saved.page(wanted, bytes).read(|| Some(reader))?;
    Some(Update {
        transcript: Some(TranscriptUpdate {
            records: records.get(),
            changes: Vec::new(),
        }),
        page: Some(Box::new(page)),
        ..Update::default()
    })
}

/// What is known of a page so far.
struct Partial {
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
}

impl Partial {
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
        self.before = self.before.saturating_sub(bytes.max(1));
        self.entries.push_front(entry);
    }

    fn push_back(&mut self, entry: Entry, bytes: usize) {
        self.after = self.after.saturating_sub(bytes.max(1));
        self.entries.push_back(entry);
    }

    /// Adds what memory lacks. `None` when the store does too.
    fn read_stored(&mut self, stored: &StoredRecords<'_, Held>) -> Result<Option<()>> {
        if let Some(named) = self.named {
            let Some(record) = stored.record_of(named)? else {
                return Ok(Some(()));
            };
            let place = record + usize::from(matches!(self.wanted, Wanted::After(_)));
            if place > self.run_start {
                return Ok(None);
            }
            (self.first, self.next) = (Some(place), place);
        }
        let Some(mut first) = self.first else {
            return Ok(Some(()));
        };
        if self.lacks_before() {
            for older in stored.records(0..first, true, self.before)? {
                if self.before == 0 {
                    break;
                }
                let Some(older) = older else {
                    return Ok(None);
                };
                first = older.record;
                self.push_front(older_entry(&older), older.bytes);
            }
            self.first = Some(first);
        }
        if self.after > 0 && !self.end && !self.read_after(stored)? {
            return Ok(None);
        }
        if !self.prompt_known {
            self.prompt = older_prompt(stored, first)?;
        }
        Ok(Some(()))
    }

    /// Adds the records up to the run, then those of the run. False when the store
    /// lacks some.
    fn read_after(&mut self, stored: &StoredRecords<'_, Held>) -> Result<bool> {
        if self.lacks_after() {
            for older in stored.records(self.next..self.run_start, false, self.after)? {
                let Some(older) = older else {
                    return Ok(false);
                };
                self.push_back(older_entry(&older), older.bytes);
                self.next = older.record + 1;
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
}

fn older_entry(older: &Older<'_, Held>) -> Entry {
    match &older.contents {
        Contents::Held((entry, _)) => entry.clone(),
        Contents::Stored(row) => {
            let record = &row.record;
            let tool = record.tool_state.as_ref();
            entry(row.block_id, &record.block, record.origin, tool)
        }
    }
}

/// The last message of the user before the record `end`, which is not in the
/// run.
fn older_prompt(stored: &StoredRecords<'_, Held>, end: usize) -> Result<Option<Prompt>> {
    let held = stored.held().filter(|(record, _)| *record < end);
    let held = held
        .rev()
        .find_map(|(record, (_, prompt))| Some((record, prompt.clone()?)));
    let saved = stored.reader().last_record_before(PROMPT_KIND, end)?;
    let saved =
        saved.and_then(|(record, block, first_line)| Some((record, prompt(block, first_line)?)));
    // Memory may hold a newer version.
    Ok(match (held, saved) {
        (Some((at, held)), Some((record, _))) if at >= record => Some(held),
        (held, saved) => saved.or(held).map(|(_, prompt)| prompt),
    })
}
