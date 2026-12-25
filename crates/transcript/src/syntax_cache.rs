//! Shared retention policy for random-access source and patch syntax.
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) const CHUNK_ROWS: usize = 128;
pub(crate) const CACHE_CHUNKS: usize = 64;
pub(crate) const CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Chunks<T> {
    entries: BTreeMap<usize, (u64, usize, Arc<T>)>,
    clock: u64,
    pub bytes: usize,
}

impl<T> Default for Chunks<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            clock: 0,
            bytes: 0,
        }
    }
}

impl<T> Chunks<T> {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn contains_key(&self, start: &usize) -> bool {
        self.entries.contains_key(start)
    }

    pub fn get(&self, start: &usize) -> Option<&T> {
        self.entries.get(start).map(|(_, _, chunk)| chunk.as_ref())
    }

    /// Retain stable destinations during a long scroll. Unlike visible rows,
    /// these are still evictable when the byte budget is tight.
    pub fn touch(&mut self, starts: impl Iterator<Item = usize>) {
        self.clock += 1;
        for start in starts {
            if let Some((stamp, ..)) = self.entries.get_mut(&start) {
                *stamp = self.clock;
            }
        }
    }

    pub fn cached(&mut self, starts: impl Iterator<Item = usize>) -> BTreeMap<usize, Arc<T>> {
        self.clock += 1;
        starts
            .filter_map(|start| {
                let (stamp, _, chunk) = self.entries.get_mut(&start)?;
                *stamp = self.clock;
                Some((start, Arc::clone(chunk)))
            })
            .collect()
    }

    pub fn insert(&mut self, start: usize, chunk: T, bytes: usize) {
        self.clock += 1;
        self.bytes += bytes;
        if let Some((_, old, _)) = self
            .entries
            .insert(start, (self.clock, bytes, Arc::new(chunk)))
        {
            self.bytes -= old;
        }
    }

    pub fn invalidate(&mut self, first: usize) {
        for (_, bytes, _) in self.entries.split_off(&first).into_values() {
            self.bytes -= bytes;
        }
    }

    /// The chunks that start in `starts`.
    pub fn range(&self, starts: std::ops::Range<usize>) -> impl Iterator<Item = &T> {
        let chunks = self.entries.range(starts);
        chunks.map(|(_, (_, _, chunk))| chunk.as_ref())
    }

    /// Keep visible chunks even when one unusually long row exceeds the
    /// target. Report evictions so speculative work isn't repeated in a loop.
    pub fn evict(&mut self, pinned: impl Fn(usize) -> bool, mut removed: impl FnMut(usize)) {
        while self.len() > CACHE_CHUNKS || self.bytes > CACHE_BYTES {
            let victim = self
                .entries
                .iter()
                .filter(|(start, _)| !pinned(**start))
                .min_by_key(|(_, (stamp, ..))| stamp)
                .map(|(start, _)| *start);
            let Some(victim) = victim else { break };
            self.bytes -= self.entries.remove(&victim).unwrap().1;
            removed(victim);
        }
    }
}
