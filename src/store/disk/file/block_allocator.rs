use crate::disk::{BlockId, BlockRuns, FreeMap};
use std::ops::Range;

/// The allocator of the blocks of a store's file.
///
/// # Note
/// - It gives the lowest free blocks first, so the file stays as short as it can.
/// - The file grows when no free blocks fit.
/// - No free block is right before the length. Freeing the blocks there shortens it instead.
#[derive(Debug)]
pub(crate) struct BlockAllocator {
    /// The block after the last block in use.
    len: u64,

    /// The free blocks, all before the length.
    free: BlockRuns,
}

impl BlockAllocator {
    //! Construction

    /// Creates the [BlockAllocator] for a file whose blocks before the `len` are all in use.
    pub(crate) fn new(len: u64) -> Self {
        Self {
            len,
            free: BlockRuns::default(),
        }
    }

    /// Creates the [BlockAllocator] for a file whose free blocks are the `map`'s, but the `held`.
    ///
    /// # Note
    /// - A held run can end past the map's length. Then the file grows to the run's end.
    /// - The blocks between the map's length and a held run past it are free.
    pub(crate) fn from_map(map: FreeMap, held: impl IntoIterator<Item = Range<u64>>) -> Self {
        let (len, free): (u64, BlockRuns) = map.into_parts();
        let mut allocator: Self = Self { len, free };
        for run in held {
            allocator.hold(run);
        }
        allocator
    }

    /// Takes the blocks of the `run` out of the free ones, and grows the file to hold them.
    fn hold(&mut self, run: Range<u64>) {
        if run.end > self.len {
            self.free.insert(self.len..run.end);
            self.len = run.end;
        }
        self.free.remove(run);
    }
}

impl BlockAllocator {
    //! Properties

    /// Gets the block after the last block in use.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Makes the map of the blocks that are free once the `freed` runs are.
    ///
    /// # Panics
    /// - If a freed block is free now, or past the length.
    pub(crate) fn free_map(&self, freed: impl IntoIterator<Item = Range<u64>>) -> FreeMap {
        let mut free: BlockRuns = self.free.clone();
        for run in freed {
            debug_assert!(run.end <= self.len);

            free.insert(run);
        }
        FreeMap::new(self.len, free)
    }

    /// Gets the free runs, each as its first block and the block after it.
    #[cfg(test)]
    pub(crate) fn free(&self) -> Vec<(u64, u64)> {
        self.free.runs().map(|run| (run.start, run.end)).collect()
    }
}

impl BlockAllocator {
    //! Allocate

    /// Allocates `count` blocks in a row, and gives the first one.
    ///
    /// # Note
    /// - They come from the lowest free run that has them. With no such run the file grows.
    ///
    /// # Panics
    /// - If the file can't grow.
    pub(crate) fn alloc_run(&mut self, count: u64) -> BlockId {
        match self.free.take_run(count) {
            Some(first) => BlockId::new(first),
            None => BlockId::new(self.grow(count)),
        }
    }

    /// Grows the file by `count` blocks, and gives the first one.
    ///
    /// # Panics
    /// - If the file can't grow.
    fn grow(&mut self, count: u64) -> u64 {
        let first: u64 = self.len;
        self.len += count;
        debug_assert!(self.len <= BlockId::MAX_INDEX + 1);

        first
    }

    /// Frees the blocks of the `run`.
    ///
    /// # Panics
    /// - If one of the blocks isn't in use.
    pub(crate) fn free_run(&mut self, run: Range<u64>) {
        debug_assert!(run.end <= self.len && !self.free.is_overlapping(&run));

        self.free.insert(run);
        if let Some(last) = self.free.last()
            && last.end == self.len
        {
            self.free.remove(last.clone());
            self.len = last.start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::iter;

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    #[test]
    fn alloc_run_grows_the_file() {
        let mut allocator: BlockAllocator = BlockAllocator::new(2);
        assert_eq!(allocator.alloc_run(3), BlockId::new(2));
        assert_eq!(allocator.alloc_run(4), BlockId::new(5));
        assert_eq!(allocator.len(), 9);
    }

    #[test]
    fn alloc_run_takes_the_lowest_that_fits() {
        let mut allocator: BlockAllocator = BlockAllocator::new(20);
        allocator.free_run(2..4);
        allocator.free_run(6..9);
        allocator.free_run(12..16);
        assert_eq!(allocator.alloc_run(3), BlockId::new(6));
        assert_eq!(allocator.alloc_run(3), BlockId::new(12));
        assert_eq!(allocator.alloc_run(3), BlockId::new(20));
        assert_eq!(allocator.free(), [(2, 4), (15, 16)]);
    }

    #[test]
    fn free_at_the_end_shortens_the_file() {
        let mut allocator: BlockAllocator = BlockAllocator::new(10);
        allocator.free_run(5..7);
        assert_eq!((allocator.len(), allocator.free()), (10, vec![(5, 7)]));
        allocator.free_run(7..10);
        assert_eq!((allocator.len(), allocator.free()), (5, vec![]));
    }

    #[test]
    fn free_map_adds_the_freed_runs() {
        let mut allocator: BlockAllocator = BlockAllocator::new(20);
        allocator.free_run(2..4);
        allocator.free_run(9..10);
        let map: FreeMap = allocator.free_map([4..6, 15..20]);
        let free: BlockRuns = allocator.free_map(iter::once(4..6)).into_parts().1;
        assert_eq!(map.len(), 15);
        assert_eq!(free.runs().collect::<Vec<Range<u64>>>(), [2..6, 9..10]);
        assert_eq!(allocator.free(), [(2, 4), (9, 10)]);
    }

    #[test]
    fn from_map() {
        let test_cases: &[(&[Run], u64, &[Run])] = &[
            (&[], 12, &[(2, 4), (5, 9)]),
            (&[(2, 4)], 12, &[(5, 9)]),
            (&[(6, 7), (3, 4)], 12, &[(2, 3), (5, 6), (7, 9)]),
            (&[(14, 15)], 15, &[(2, 4), (5, 9), (12, 14)]),
            (&[(12, 15), (20, 21)], 21, &[(2, 4), (5, 9), (15, 20)]),
        ];
        for (held, len, free) in test_cases {
            let mut runs: BlockRuns = BlockRuns::default();
            runs.insert(2..4);
            runs.insert(5..9);
            let map: FreeMap = FreeMap::new(12, runs);
            let runs = held.iter().map(|(start, end)| *start..*end);
            let allocator: BlockAllocator = BlockAllocator::from_map(map, runs);
            let expected: (u64, Vec<Run>) = (*len, free.to_vec());
            assert_eq!(
                (allocator.len(), allocator.free()),
                expected,
                "held: {held:?}"
            );
        }
    }
}
