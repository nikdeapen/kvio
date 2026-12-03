use crate::disk::BlockBuf;

/// The location of a block in a block file.
#[must_use]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub(crate) struct BlockId {
    index: u64,
}

impl BlockId {
    //! Constants

    /// The largest index whose byte offset fits in a `u64`.
    pub(crate) const MAX_INDEX: u64 = u64::MAX / BlockBuf::BLOCK_SIZE as u64;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset() {
        assert_eq!(BlockId::new(0).offset(), 0);
        assert_eq!(BlockId::new(3).index(), 3);
        assert_eq!(BlockId::new(3).offset(), 3 * 4096);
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
