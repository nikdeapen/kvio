use crate::disk::{BlockChange, BlockId, BlockRuns, FreeMap};

/// A new base of a map of the free blocks, which is encoded while its allocator is unlocked.
///
/// # Note
/// - It has the allocator's free runs, which stay as they are while it's encoded.
/// - Give it back to the allocator once it's encoded. See [BlockAllocator::end_base].
///
/// [BlockAllocator::end_base]: crate::disk::BlockAllocator::end_base
#[derive(Debug)]
pub(crate) struct MapBase {
    /// The block after the last block in use.
    len: u64,

    free: BlockRuns,

    /// The blocks that the base's checkpoint frees.
    freed: BlockRuns,

    /// The blocks of the saved map, which are free once the base is saved.
    old: Vec<BlockId>,

    /// The encoded base, once it's encoded.
    bytes: Vec<u8>,
}

impl MapBase {
    //! Construction

    /// Creates the [MapBase] of a file with the `len` and the `free` runs, which is yet to be encoded.
    ///
    /// # Note
    /// - The base frees the `freed` blocks and the `old` blocks of the saved map.
    pub(crate) fn new(len: u64, free: BlockRuns, freed: BlockRuns, old: Vec<BlockId>) -> Self {
        Self {
            len,
            free,
            freed,
            old,
            bytes: Vec::default(),
        }
    }
}

impl MapBase {
    //! Encoding

    /// Encodes the base.
    pub(crate) fn encode(&mut self) {
        let changes = self.free.runs().map(BlockChange::Freed);
        self.bytes = FreeMap::encode(None, self.len, changes, &self.freed);
    }
}

impl MapBase {
    //! Conversion

    /// Converts the base into its free runs, its encoded bytes and the blocks of the saved map.
    pub(crate) fn into_parts(self) -> (BlockRuns, Vec<u8>, Vec<BlockId>) {
        (self.free, self.bytes, self.old)
    }
}
