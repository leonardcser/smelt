//! Where resident blocks sit: runs of blocks in transcript order, and the
//! blocks pinned at a record outside them.

use super::BlockId;
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;

/// Blocks in transcript order, each marked as a record or not, with their
/// record count and an index of where each sits and how many records come
/// before it. The count is always current; the index is built on first use
/// after a change that moves it, and appending and popping keep it.
#[derive(Debug, Default)]
pub(super) struct BlockRun {
    ids: Vec<BlockId>,
    /// Whether each block of `ids` is a record.
    persisted: Vec<bool>,
    records: usize,
    index: OnceCell<RunIndex>,
}

#[derive(Debug, Default)]
struct RunIndex {
    position: HashMap<BlockId, usize>,
    /// Records before each block of the run.
    records_before: Vec<usize>,
}

impl Deref for BlockRun {
    type Target = [BlockId];

    fn deref(&self) -> &[BlockId] {
        &self.ids
    }
}

impl<'a> IntoIterator for &'a BlockRun {
    type Item = &'a BlockId;
    type IntoIter = std::slice::Iter<'a, BlockId>;

    fn into_iter(self) -> Self::IntoIter {
        self.ids.iter()
    }
}

impl BlockRun {
    /// The run of `ids`, the records among them as `persisted` says.
    pub(super) fn new(ids: Vec<BlockId>, persisted: impl Fn(BlockId) -> bool) -> Self {
        let persisted = ids.iter().map(|id| persisted(*id)).collect::<Vec<_>>();
        Self {
            records: persisted.iter().filter(|persisted| **persisted).count(),
            ids,
            persisted,
            index: OnceCell::new(),
        }
    }

    fn index(&self) -> &RunIndex {
        self.index.get_or_init(|| {
            let mut index = RunIndex {
                position: HashMap::with_capacity(self.ids.len()),
                records_before: Vec::with_capacity(self.ids.len()),
            };
            let mut records = 0;
            for (position, (id, persisted)) in self.ids.iter().zip(&self.persisted).enumerate() {
                index.position.insert(*id, position);
                index.records_before.push(records);
                records += usize::from(*persisted);
            }
            index
        })
    }

    /// Index of block `id` in the run.
    pub(super) fn position(&self, id: BlockId) -> Option<usize> {
        self.index().position.get(&id).copied()
    }

    /// Records of the run before index `index`; all of them at the end.
    pub(super) fn records_before(&self, index: usize) -> usize {
        if index >= self.ids.len() {
            return self.records;
        }
        self.index().records_before[index]
    }

    /// Records of the run.
    pub(super) fn records(&self) -> usize {
        self.records
    }

    /// Index of the block of the run's record `nth`, counted from the run's
    /// first record.
    pub(super) fn position_of_record(&self, nth: usize) -> Option<usize> {
        if nth >= self.records {
            return None;
        }
        // The last block with `nth` records before it is the record itself:
        // the block after it has one more.
        Some(
            self.index()
                .records_before
                .partition_point(|before| *before <= nth)
                .saturating_sub(1),
        )
    }

    /// Every block of the run with the records before it, its first record
    /// being `first`, and whether it is a record.
    pub(super) fn sequence(
        &self,
        first: usize,
    ) -> impl Iterator<Item = (usize, BlockId, bool)> + '_ {
        let mut record = first;
        self.ids
            .iter()
            .zip(&self.persisted)
            .map(move |(id, persisted)| {
                let at = (record, *id, *persisted);
                record += usize::from(*persisted);
                at
            })
    }

    /// The records of the run, its first record being `first`, after
    /// `record` ascending when `forward`, else before it descending.
    pub(super) fn records_toward(
        &self,
        first: usize,
        record: usize,
        forward: bool,
    ) -> Box<dyn Iterator<Item = (usize, BlockId)> + '_> {
        let blocks = self.ids.iter().copied().zip(self.persisted.iter().copied());
        if forward {
            let nth = (record + 1).saturating_sub(first);
            let Some(start) = self.position_of_record(nth) else {
                return Box::new(std::iter::empty());
            };
            Box::new(
                blocks
                    .skip(start)
                    .filter(|(_, persisted)| *persisted)
                    .enumerate()
                    .map(move |(offset, (id, _))| (first + nth + offset, id)),
            )
        } else {
            let before = record.saturating_sub(first).min(self.records);
            let Some(end) = before
                .checked_sub(1)
                .and_then(|nth| self.position_of_record(nth))
            else {
                return Box::new(std::iter::empty());
            };
            Box::new(
                blocks
                    .take(end + 1)
                    .rev()
                    .filter(|(_, persisted)| *persisted)
                    .enumerate()
                    .map(move |(offset, (id, _))| (first + before - 1 - offset, id)),
            )
        }
    }

    /// Puts `id` at `index`, a record when `persisted`. Appending keeps the
    /// index.
    pub(super) fn insert(&mut self, index: usize, id: BlockId, persisted: bool) {
        let appended = index == self.ids.len();
        let last_persisted = self.persisted.last().copied().unwrap_or(false);
        self.records += usize::from(persisted);
        self.ids.insert(index, id);
        self.persisted.insert(index, persisted);
        match self.index.get_mut() {
            Some(run_index) if appended => {
                let records = run_index
                    .records_before
                    .last()
                    .map_or(0, |before| before + usize::from(last_persisted));
                run_index.position.insert(id, index);
                run_index.records_before.push(records);
            }
            _ => {
                self.index.take();
            }
        }
    }

    pub(super) fn push(&mut self, id: BlockId, persisted: bool) {
        self.insert(self.ids.len(), id, persisted);
    }

    /// Takes the block at `index` out. Popping the last keeps the index.
    pub(super) fn remove(&mut self, index: usize) -> BlockId {
        let id = self.ids.remove(index);
        self.records -= usize::from(self.persisted.remove(index));
        match self.index.get_mut() {
            Some(run_index) if index == self.ids.len() => {
                run_index.position.remove(&id);
                run_index.records_before.pop();
            }
            _ => {
                self.index.take();
            }
        }
        id
    }

    /// Takes out the blocks before index `end`.
    pub(super) fn drain_front(&mut self, end: usize) -> Vec<BlockId> {
        self.records -= self
            .persisted
            .drain(..end)
            .filter(|persisted| *persisted)
            .count();
        self.index.take();
        self.ids.drain(..end).collect()
    }

    /// Takes out the blocks from index `len` on.
    pub(super) fn truncate(&mut self, len: usize) -> Vec<BlockId> {
        self.records -= self
            .persisted
            .drain(len..)
            .filter(|persisted| *persisted)
            .count();
        self.index.take();
        self.ids.drain(len..).collect()
    }

    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.persisted.clear();
        self.records = 0;
        self.index.take();
    }

    /// Block `id`, when it is in the run, is a record when `persisted`, else
    /// not. Only the blocks after it count it, so the last block moves no
    /// index.
    pub(super) fn set_persisted(&mut self, id: BlockId, persisted: bool) {
        let Some(at) = self.position(id) else {
            return;
        };
        if self.persisted[at] == persisted {
            return;
        }
        self.persisted[at] = persisted;
        if persisted {
            self.records += 1;
        } else {
            self.records -= 1;
        }
        if at + 1 != self.ids.len() {
            self.index.take();
        }
    }

    /// Takes which blocks are records from `persisted` again, after changes
    /// not reported one by one.
    pub(super) fn recount(&mut self, persisted: impl Fn(BlockId) -> bool) {
        *self = Self::new(std::mem::take(&mut self.ids), persisted);
    }

    /// Whether the records, the count and any built index match the run as
    /// `persisted` says now.
    pub(super) fn is_consistent(&self, persisted: impl Fn(BlockId) -> bool) -> bool {
        let fresh = Self::new(self.ids.clone(), persisted);
        self.persisted == fresh.persisted
            && self.records == fresh.records
            && self.index.get().is_none_or(|index| {
                let rebuilt = fresh.index();
                index.position == rebuilt.position && index.records_before == rebuilt.records_before
            })
    }
}

/// Resident blocks outside the runs, each at its record, found by record or
/// by block.
#[derive(Debug, Default)]
pub(super) struct PinnedBlocks {
    by_record: BTreeMap<usize, BlockId>,
    records: HashMap<BlockId, usize>,
}

impl PinnedBlocks {
    pub(super) fn get(&self, record: usize) -> Option<BlockId> {
        self.by_record.get(&record).copied()
    }

    pub(super) fn contains_record(&self, record: usize) -> bool {
        self.by_record.contains_key(&record)
    }

    /// The record block `id` is pinned at.
    pub(super) fn record_of(&self, id: BlockId) -> Option<usize> {
        self.records.get(&id).copied()
    }

    /// Pinned blocks by record, ascending.
    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, BlockId)> + '_ {
        self.by_record.iter().map(|(record, id)| (*record, *id))
    }

    /// Pinned blocks after `record` ascending when `forward`, else before
    /// it descending.
    pub(super) fn toward(
        &self,
        record: usize,
        forward: bool,
    ) -> Box<dyn Iterator<Item = (usize, BlockId)> + '_> {
        let pin = |(record, id): (&usize, &BlockId)| (*record, *id);
        if forward {
            Box::new(self.by_record.range(record + 1..).map(pin))
        } else {
            Box::new(self.by_record.range(..record).rev().map(pin))
        }
    }

    pub(super) fn len(&self) -> usize {
        self.by_record.len()
    }

    /// Whether the two maps hold the same pins.
    pub(super) fn is_consistent(&self) -> bool {
        self.by_record.len() == self.records.len()
            && self
                .by_record
                .iter()
                .all(|(record, id)| self.records.get(id) == Some(record))
    }

    pub(super) fn insert(&mut self, record: usize, id: BlockId) {
        if let Some(old) = self.by_record.insert(record, id) {
            self.records.remove(&old);
        }
        if let Some(old) = self.records.insert(id, record) {
            if old != record {
                self.by_record.remove(&old);
            }
        }
    }

    pub(super) fn remove(&mut self, record: usize) -> Option<BlockId> {
        let id = self.by_record.remove(&record)?;
        self.records.remove(&id);
        Some(id)
    }

    pub(super) fn clear(&mut self) {
        self.by_record.clear();
        self.records.clear();
    }

    /// Takes out the blocks at `record` and later.
    pub(super) fn split_off(&mut self, record: usize) -> Vec<BlockId> {
        let after = self.by_record.split_off(&record);
        after
            .into_values()
            .inspect(|id| {
                self.records.remove(id);
            })
            .collect()
    }

    /// A record now sits at `idx`: the pinned ones from there on, other than
    /// `id`, moved one later.
    pub(super) fn record_inserted(&mut self, idx: usize, id: BlockId) {
        self.remap(|record, pinned| {
            Some(if pinned != id && record >= idx {
                record + 1
            } else {
                record
            })
        });
    }

    /// The record at `idx` is gone, its pin with it; the later ones moved one
    /// earlier.
    pub(super) fn record_removed(&mut self, idx: usize) {
        self.remap(|record, _| match record.cmp(&idx) {
            std::cmp::Ordering::Less => Some(record),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(record - 1),
        });
    }

    fn remap(&mut self, to: impl Fn(usize, BlockId) -> Option<usize>) {
        let pins = std::mem::take(&mut self.by_record);
        self.records.clear();
        for (record, id) in pins {
            if let Some(record) = to(record, id) {
                self.by_record.insert(record, id);
                self.records.insert(id, record);
            }
        }
    }
}

impl FromIterator<(usize, BlockId)> for PinnedBlocks {
    fn from_iter<I: IntoIterator<Item = (usize, BlockId)>>(pins: I) -> Self {
        let mut pinned = Self::default();
        for (record, id) in pins {
            pinned.insert(record, id);
        }
        pinned
    }
}

impl Extend<(usize, BlockId)> for PinnedBlocks {
    fn extend<I: IntoIterator<Item = (usize, BlockId)>>(&mut self, pins: I) {
        for (record, id) in pins {
            self.insert(record, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: u64) -> Vec<BlockId> {
        (0..n).map(BlockId).collect()
    }

    #[test]
    fn run_finds_blocks_and_records_across_unsaved_blocks() {
        // Odd blocks are never saved.
        let persisted = |id: BlockId| id.0.is_multiple_of(2);
        let mut run = BlockRun::new(ids(5), persisted);
        assert_eq!(run.records(), 3);
        assert_eq!(run.position(BlockId(3)), Some(3));
        assert_eq!(run.records_before(3), 2);
        assert_eq!(run.position_of_record(1), Some(2));
        assert_eq!(run.position_of_record(3), None);
        assert_eq!(
            run.records_toward(10, 10, true).collect::<Vec<_>>(),
            [(11, BlockId(2)), (12, BlockId(4))]
        );
        assert_eq!(
            run.records_toward(10, 12, false).collect::<Vec<_>>(),
            [(11, BlockId(2)), (10, BlockId(0))]
        );

        run.push(BlockId(5), false);
        assert_eq!(run.position(BlockId(5)), Some(5));
        assert_eq!(run.records_before(5), 3);
        run.insert(0, BlockId(6), true);
        assert_eq!(run.position(BlockId(0)), Some(1));
        assert_eq!(run.records(), 4);
        assert_eq!(run.remove(0), BlockId(6));
        assert_eq!(run.drain_front(2), ids(2));
        // Left: 2, 3 (never saved), 4, 5 (never saved).
        assert_eq!(run.position_of_record(1), Some(2));
        assert_eq!(run.records(), 2);

        run.set_persisted(BlockId(3), true);
        assert_eq!(run.records(), 3);
        assert_eq!(run.position_of_record(2), Some(2));
        assert!(run.is_consistent(|id| id.0.is_multiple_of(2) || id.0 == 3));
        assert_eq!(run.truncate(1), [BlockId(3), BlockId(4), BlockId(5)]);
        assert_eq!(run.records(), 1);
    }

    #[test]
    fn pins_follow_record_inserts_and_removes() {
        let mut pinned = [(2, BlockId(10)), (5, BlockId(11))]
            .into_iter()
            .collect::<PinnedBlocks>();
        pinned.record_inserted(3, BlockId(99));
        assert_eq!(pinned.record_of(BlockId(11)), Some(6));
        assert_eq!(pinned.get(2), Some(BlockId(10)));
        pinned.record_removed(2);
        assert_eq!(pinned.record_of(BlockId(10)), None);
        assert_eq!(pinned.get(5), Some(BlockId(11)));
        assert_eq!(pinned.split_off(5), vec![BlockId(11)]);
        assert_eq!(pinned.len(), 0);
    }
}
