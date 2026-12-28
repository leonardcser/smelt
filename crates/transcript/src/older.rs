//! The records that come before the run of a [`BlockHistory`]. Memory has every
//! block from some record on, the run, and before it only a few. The store has the
//! others.

use crate::transcript_model::{BlockHistory, BlockId, TranscriptBlockRecordWithId};
use smelt_store::{Result, SessionReader};
use std::borrow::Borrow;
use std::ops::Range;

/// The records before the run as memory knew them at some time, for a thread that
/// may wait for the store.
pub(crate) struct OlderRecords<T> {
    /// How many there are, which is where the run starts.
    count: usize,
    /// The ones that memory has. The store may lack them or hold an older version.
    held: Vec<(usize, BlockId, T)>,
    /// Whether the store numbers records as memory does.
    aligned: bool,
    /// A record of the run that the store has.
    known: Option<(usize, BlockId)>,
}

/// The same with the store open, which has all of them.
pub(crate) struct StoredRecords<'a, T> {
    older: &'a OlderRecords<T>,
    reader: &'a SessionReader,
}

/// A record that comes before the run.
pub(crate) struct Older<'a, T> {
    pub record: usize,
    /// How much the store has of it.
    pub bytes: usize,
    pub contents: Contents<'a, T>,
}

pub(crate) enum Contents<'a, T> {
    Held(&'a T),
    Stored(Box<TranscriptBlockRecordWithId>),
}

impl<T> OlderRecords<T> {
    pub fn of(history: &BlockHistory) -> Self {
        let count = history.first_record();
        // Every version of the store has it that numbers records as memory does.
        let run = history.resident_records();
        let mut run = run.skip_while(|(record, _)| *record < count);
        Self {
            count,
            held: Vec::new(),
            aligned: history.stored_layout().is_some(),
            known: run.find(|(_, id)| !history.is_unsaved(*id)),
        }
    }

    /// Takes what `hold` makes of each record that `history` has.
    pub fn hold(&mut self, history: &BlockHistory, hold: impl Fn(BlockId) -> T) {
        let records = history.resident_records();
        self.held = records
            .take_while(|(record, _)| *record < self.count)
            .map(|(record, id)| (record, id, hold(id)))
            .collect();
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// What `read` finds in one version of the store, which `open` gives. `None`
    /// when that can't be read now, or is no longer as memory was.
    pub fn read<S: Borrow<SessionReader>, R>(
        &self,
        open: impl FnOnce() -> Option<S>,
        read: impl FnOnce(&StoredRecords<'_, T>) -> Result<Option<R>>,
    ) -> Option<R> {
        let store = self.aligned.then(open).flatten()?;
        let reader: &SessionReader = store.borrow();
        let read = |reader: &SessionReader| {
            if let Some((record, block)) = self.known {
                if reader.transcript_block_idx_at_record(record)? != Some(block.get()) {
                    return Ok(None);
                }
            }
            let older = self;
            read(&StoredRecords { older, reader })
        };
        reader.read_snapshot(read).ok()?
    }
}

impl<'a, T> StoredRecords<'a, T> {
    pub fn reader(&self) -> &'a SessionReader {
        self.reader
    }

    /// The ones that memory had, oldest first.
    pub fn held(&self) -> impl DoubleEndedIterator<Item = (usize, &'a T)> {
        let held = self.older.held.iter();
        held.map(|(record, _, held)| (*record, held))
    }

    /// Which record holds block `id`.
    pub fn record_of(&self, id: u64) -> Result<Option<usize>> {
        let mut held = self.older.held.iter();
        match held.find(|(_, held, _)| held.get() == id) {
            Some((record, ..)) => Ok(Some(*record)),
            None => self.reader.transcript_record_index_for_block_idx(id),
        }
    }

    /// About `bytes` of the records `part`, from its start, or from its end if it
    /// goes `backward`. An item is `None` if its record can't be read.
    pub fn records(
        &self,
        part: Range<usize>,
        backward: bool,
        bytes: usize,
    ) -> Result<impl Iterator<Item = Option<Older<'a, T>>>> {
        let mut rows = match backward {
            true => self.reader.transcript_before(part.end, bytes)?,
            false => self.reader.transcript_from(part.start, bytes)?,
        };
        if backward {
            rows.reverse();
        }
        let older = self.older;
        let rows = rows.into_iter().take(part.len()).enumerate();
        Ok(rows.map(move |(at, row)| {
            let record = match backward {
                true => part.end - 1 - at,
                false => part.start + at,
            };
            let bytes = row.bytes();
            let held = older.held.binary_search_by_key(&record, |(at, ..)| *at);
            let contents = match held {
                Ok(at) => Contents::Held(&older.held[at].2),
                Err(_) => Contents::Stored(Box::new(row.try_into().ok()?)),
            };
            Some(Older {
                record,
                bytes,
                contents,
            })
        }))
    }
}
