use std::fmt::{Debug, Formatter};

const _: () = assert!(size_of::<Block>() == BlockBuf::BLOCK_SIZE);
const _: () = assert!(align_of::<Block>() == BlockBuf::BLOCK_SIZE);

/// A buffer of whole blocks, aligned for direct I/O.
#[derive(Clone)]
pub(crate) struct BlockBuf {
    blocks: Vec<Block>,
}

/// The bytes of one block of a [BlockBuf], aligned to the block size.
#[repr(C, align(4096))]
#[derive(Clone)]
struct Block {
    bytes: [u8; BlockBuf::BLOCK_SIZE],
}

impl BlockBuf {
    //! Constants

    /// The size of a block in bytes.
    pub(crate) const BLOCK_SIZE: usize = 4096;
}

impl BlockBuf {
    //! Construction

    /// Creates the [BlockBuf] with the number of `blocks` and every byte zero.
    pub(crate) fn new(blocks: usize) -> Self {
        let block: Block = Block {
            bytes: [0; Self::BLOCK_SIZE],
        };
        Self {
            blocks: vec![block; blocks],
        }
    }
}

impl BlockBuf {
    //! Properties

    /// Gets the number of blocks.
    #[cfg(test)]
    pub(crate) fn blocks(&self) -> usize {
        self.blocks.len()
    }

    /// Gets the bytes of every block.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        let len: usize = self.blocks.len() * Self::BLOCK_SIZE;
        // SAFETY: A `Block` is `BLOCK_SIZE` bytes with no padding, so the blocks of the `Vec` are
        // `len` initialized bytes in one allocation.
        unsafe { std::slice::from_raw_parts(self.blocks.as_ptr().cast::<u8>(), len) }
    }

    /// Gets the bytes of every block to change them.
    pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8] {
        let len: usize = self.blocks.len() * Self::BLOCK_SIZE;
        // SAFETY: A `Block` is `BLOCK_SIZE` bytes with no padding, so the blocks of the `Vec` are
        // `len` initialized bytes in one allocation. Every byte value is valid in a `Block`.
        unsafe { std::slice::from_raw_parts_mut(self.blocks.as_mut_ptr().cast::<u8>(), len) }
    }
}

impl Debug for BlockBuf {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockBuf")
            .field("blocks", &self.blocks.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_is_zeroed() {
        let buffer: BlockBuf = BlockBuf::new(3);
        assert_eq!(buffer.blocks(), 3);
        assert_eq!(buffer.as_bytes().len(), 3 * BlockBuf::BLOCK_SIZE);
        assert!(buffer.as_bytes().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn no_blocks() {
        let mut buffer: BlockBuf = BlockBuf::new(0);
        assert_eq!(buffer.blocks(), 0);
        assert!(buffer.as_bytes().is_empty());
        assert!(buffer.as_bytes_mut().is_empty());
    }

    #[test]
    fn aligned_to_block_size() {
        let buffer: BlockBuf = BlockBuf::new(2);
        assert_eq!(
            buffer.as_bytes().as_ptr() as usize % BlockBuf::BLOCK_SIZE,
            0
        );
    }

    #[test]
    fn bytes_span_blocks() {
        let mut buffer: BlockBuf = BlockBuf::new(2);
        let last: usize = 2 * BlockBuf::BLOCK_SIZE - 1;
        buffer.as_bytes_mut()[BlockBuf::BLOCK_SIZE] = 7;
        buffer.as_bytes_mut()[last] = 9;
        assert_eq!(buffer.as_bytes()[BlockBuf::BLOCK_SIZE - 1], 0);
        assert_eq!(buffer.as_bytes()[BlockBuf::BLOCK_SIZE], 7);
        assert_eq!(buffer.as_bytes()[last], 9);
    }

    #[test]
    fn clone_copies_bytes() {
        let mut buffer: BlockBuf = BlockBuf::new(1);
        buffer.as_bytes_mut()[7] = 7;
        let copy: BlockBuf = buffer.clone();
        buffer.as_bytes_mut()[7] = 8;
        assert_eq!(copy.as_bytes()[7], 7);
    }
}
