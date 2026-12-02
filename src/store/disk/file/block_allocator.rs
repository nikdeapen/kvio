use crate::disk::{BlockId, BlockRuns};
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

    /// Creates the [BlockAllocator] for a file whose blocks before the `start` are in use.
    ///
    /// # Note
    /// - Past the `start`, only the blocks of the `held` runs are in use.
    pub(crate) fn with_held(start: u64, held: impl IntoIterator<Item = Range<u64>>) -> Self {
        let held: Vec<Range<u64>> = held.into_iter().collect();
        let len: u64 = held.iter().map(|run| run.end).fold(start, u64::max);
        let mut free: BlockRuns = BlockRuns::default();
        if start < len {
            free.insert(start..len);
        }
        for run in held {
            free.remove(run);
        }
        Self { len, free }
    }
}

impl BlockAllocator {
    //! Properties

    /// Gets the block after the last block in use.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Gets the free runs, each as its first block and the block after it.
    #[cfg(test)]
    pub(crate) fn free(&self) -> Vec<(u64, u64)> {
        self.free.runs().map(|run| (run.start, run.end)).collect()
    }
}

impl BlockAllocator {
    //! Allocate

    /// Allocates the `count` lowest free blocks, growing the file if too few are free.
    ///
    /// # Panics
    /// - If the file can't grow.
    pub(crate) fn alloc(&mut self, count: u64) -> Vec<BlockId> {
        let mut blocks: Vec<BlockId> = Vec::default();
        while (blocks.len() as u64) < count {
            match self.free.pop_first() {
                Some(index) => blocks.push(BlockId::new(index)),
                None => {
                    let first: u64 = self.grow(count - blocks.len() as u64);
                    blocks.extend((first..self.len).map(BlockId::new));
                }
            }
        }
        blocks
    }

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

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    /// Gets the indexes of the `blocks`.
    fn indexes(blocks: &[BlockId]) -> Vec<u64> {
        blocks.iter().map(|block| block.index()).collect()
    }

    #[test]
    fn alloc_grows_the_file() {
        let mut allocator: BlockAllocator = BlockAllocator::new(2);
        assert_eq!(indexes(&allocator.alloc(3)), [2, 3, 4]);
        assert_eq!(allocator.alloc_run(4), BlockId::new(5));
        assert_eq!(allocator.len(), 9);
    }

    #[test]
    fn alloc_takes_the_lowest_free_blocks() {
        let mut allocator: BlockAllocator = BlockAllocator::new(10);
        allocator.free_run(3..5);
        allocator.free_run(7..8);
        assert_eq!(indexes(&allocator.alloc(4)), [3, 4, 7, 10]);
        assert_eq!(allocator.len(), 11);
        assert_eq!(allocator.free(), []);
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
    fn with_held() {
        let test_cases: &[(&[Run], u64, &[Run])] = &[
            (&[], 2, &[]),
            (&[(2, 5)], 5, &[]),
            (&[(4, 5), (9, 12)], 12, &[(2, 4), (5, 9)]),
            (&[(9, 12), (4, 5), (10, 11)], 12, &[(2, 4), (5, 9)]),
        ];
        for (held, len, free) in test_cases {
            let runs = held.iter().map(|(start, end)| *start..*end);
            let allocator: BlockAllocator = BlockAllocator::with_held(2, runs);
            let expected: (u64, Vec<Run>) = (*len, free.to_vec());
            assert_eq!(
                (allocator.len(), allocator.free()),
                expected,
                "held: {held:?}"
            );
        }
    }
}
