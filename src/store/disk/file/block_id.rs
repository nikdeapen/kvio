use crate::disk::BlockBuf;
use std::ops::Range;

/// The location of a block in a block file.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub(crate) struct BlockId {
    index: u64,
}

impl BlockId {
    //! Constants

    /// The largest index whose byte offset fits in an `i64`.
    pub(crate) const MAX_INDEX: u64 = i64::MAX as u64 / BlockBuf::BLOCK_SIZE as u64;
}

impl BlockId {
    //! Construction

    /// Creates the [BlockId].
    ///
    /// # Panics
    /// - If the `index` is above [BlockId::MAX_INDEX].
    pub(crate) fn new(index: u64) -> Self {
        debug_assert!(index <= Self::MAX_INDEX);

        Self { index }
    }
}

impl BlockId {
    //! Properties

    /// Gets the block's index in the file.
    pub(crate) fn index(self) -> u64 {
        self.index
    }

    /// Gets the block's byte offset in the file.
    pub(crate) fn offset(self) -> u64 {
        self.index * BlockBuf::BLOCK_SIZE as u64
    }

    /// Gets the `count` blocks in a row from this one on.
    pub(crate) fn run(self, count: u64) -> Vec<BlockId> {
        (self.index..self.index + count).map(Self::new).collect()
    }
}

impl BlockId {
    //! Runs

    /// Gets the runs of the `blocks` that are in a row, in rising order.
    pub(crate) fn runs(blocks: &[BlockId]) -> Vec<Range<u64>> {
        let mut blocks: Vec<BlockId> = blocks.to_vec();
        blocks.sort_unstable();
        let mut runs: Vec<Range<u64>> = Vec::default();
        for block in blocks {
            match runs.last_mut() {
                Some(last) if last.end == block.index => last.end += 1,
                _ => runs.push(block.index..block.index + 1),
            }
        }
        runs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset() {
        assert_eq!(BlockId::new(0).offset(), 0);
        assert_eq!(BlockId::new(3).index(), 3);
        assert_eq!(BlockId::new(3).offset(), 3 * 4096);
    }

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    #[test]
    fn runs() {
        let test_cases: &[(&[u64], &[Run])] = &[
            (&[], &[]),
            (&[4], &[(4, 5)]),
            (&[5, 4], &[(4, 6)]),
            (&[9, 2, 7, 3, 8, 0], &[(0, 1), (2, 4), (7, 10)]),
        ];
        for (indexes, expected) in test_cases {
            let blocks: Vec<BlockId> = indexes.iter().map(|index| BlockId::new(*index)).collect();
            let runs: Vec<Range<u64>> = BlockId::runs(&blocks);
            let runs: Vec<Run> = runs.iter().map(|run| (run.start, run.end)).collect();
            assert_eq!(runs, *expected, "indexes: {indexes:?}");
        }
    }

    #[test]
    fn max_index_offset_fits() {
        let block: BlockId = BlockId::new(BlockId::MAX_INDEX);
        assert_eq!(
            block.offset() / BlockBuf::BLOCK_SIZE as u64,
            BlockId::MAX_INDEX
        );
    }
}
