use alloc::{boxed::Box, vec::Vec};
use core::mem::size_of;

use quick_cache::{
    Weighter,
    sync::{Cache, EntryAction, EntryResult},
};

#[derive(Clone)]
struct BlockRange {
    first: Box<[u8]>,
    last: Box<[u8]>,
    count: usize,
}

#[derive(Clone, Default)]
struct DirIndex {
    blocks: Vec<BlockRange>,
    name_bytes: usize,
}

impl DirIndex {
    fn bytes(&self) -> usize {
        size_of::<(u64, Self)>()
            + self.blocks.capacity() * size_of::<BlockRange>()
            + self.name_bytes
    }

    fn append(
        &mut self,
        block: u64,
        count: usize,
        first: &[u8],
        last: &[u8],
        budget: usize,
    ) -> bool {
        // Never infer ordering across an unvisited, overlapping or out-of-order block.
        if block != self.blocks.len() as u64
            || self.blocks.last().is_some_and(|r| &*r.last >= first)
        {
            return false;
        }
        let names = first.len() + last.len();
        let full = self.blocks.len() == self.blocks.capacity();
        let extra_slots = if full { self.blocks.len().max(1) } else { 0 };
        if self.bytes() + names + extra_slots * size_of::<BlockRange>() > budget {
            return false;
        }
        if full {
            self.blocks.reserve_exact(extra_slots);
        }
        self.blocks.push(BlockRange {
            first: first.into(),
            last: last.into(),
            count,
        });
        self.name_bytes += names;
        true
    }
}

#[derive(Clone)]
struct IndexWeight;

impl Weighter<u64, DirIndex> for IndexWeight {
    fn weight(&self, _: &u64, index: &DirIndex) -> u64 {
        index.bytes() as u64
    }
}

#[derive(Debug)]
pub struct LookupCache {
    dirs: Cache<u64, DirIndex, IndexWeight>,
    budget: usize,
}

impl LookupCache {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            dirs: Cache::with_weighter(32, budget as u64, IndexWeight),
            budget,
        }
    }

    /// Candidate (block, entry count) and first unknown block. No cache guard spans I/O.
    pub(crate) fn prefix(&self, dir: u64, name: &[u8]) -> (Option<(u64, usize)>, u64) {
        match self.dirs.entry(&dir, None, |_, index| {
            let i = index.blocks.partition_point(|r| &*r.last < name);
            let candidate = index
                .blocks
                .get(i)
                .filter(|r| &*r.first <= name)
                .map(|r| (i as u64, r.count));
            EntryAction::Retain((candidate, index.blocks.len() as u64))
        }) {
            EntryResult::Retained(plan) => plan,
            _ => (None, 0),
        }
    }

    pub(crate) fn record(&self, dir: u64, block: u64, count: usize, first: &[u8], last: &[u8]) {
        match self.dirs.entry(&dir, None, |_, index| {
            EntryAction::Retain(index.append(block, count, first, last, self.budget))
        }) {
            EntryResult::Vacant(guard) if block == 0 => {
                let mut index = DirIndex::default();
                if index.append(block, count, first, last, self.budget) {
                    let _ = guard.insert(index);
                }
            }
            // In-place growth updates the weight but doesn't trigger eviction on its own.
            EntryResult::Retained(true) if self.dirs.weight() > self.budget as u64 => {
                self.dirs.set_capacity(self.budget as u64);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growing_resident_indexes_obey_the_shared_budget() {
        let cache = LookupCache::new(512);
        for block in 0..8u64 {
            let name = block.to_be_bytes();
            for dir in 0..3 {
                cache.record(dir, block, 1, &name, &name);
                assert!(cache.dirs.weight() <= 512);
            }
        }
    }

    #[test]
    fn oversized_directory_keeps_a_prefix_and_cold_directories_are_evicted() {
        let cache = LookupCache::new(512);
        for i in 0..256u64 {
            let name = i.to_be_bytes();
            cache.record(0, i, 1, &name, &name);
        }
        let (candidate, prefix) = cache.prefix(0, &0u64.to_be_bytes());
        assert_eq!(candidate, Some((0, 1)));
        assert!((1..256).contains(&prefix));

        for dir in 1..64 {
            cache.record(dir, 0, 1, b"a", b"a");
            cache.record(dir, 1, 1, b"b", b"b");
            assert!(cache.dirs.weight() <= 512);
        }
        let evicted = (1..64).find(|dir| cache.prefix(*dir, b"a").1 == 0).unwrap();
        cache.record(evicted, 1, 1, b"b", b"b"); // A stale reader must not leave a hole.
        assert_eq!(cache.prefix(evicted, b"b"), (None, 0));
    }
}
