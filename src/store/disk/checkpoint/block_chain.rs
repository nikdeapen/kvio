use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::slice::ChunksExactMut;

/// The rules for bytes that are stored over a chain of blocks.
///
/// # Note
/// - Each block holds a part of the bytes, and names the next block.
/// - A block is its checksum, a mark, the next block's index, its part's length, then its part.
/// - The checksum is the crc32c of the rest of the block.
pub(crate) struct BlockChain;

impl BlockChain {
    //! Constants

    /// The bytes that one block holds.
    pub(crate) const PART_LEN: usize = BlockBuf::BLOCK_SIZE - Self::PART_AT;

    /// The mark of a chain's block.
    const MARK: [u8; 4] = *b"kvch";

    /// The offset of the mark.
    const MARK_AT: usize = 4;

    /// The offset of the next block's index.
    const NEXT_AT: usize = 8;

    /// The offset of the length of the block's part.
    const LEN_AT: usize = 16;

    /// The offset of the block's part.
    const PART_AT: usize = 20;

    /// The index that the last block names as the next one.
    const END: u64 = u64::MAX;

    /// The most blocks that one write writes.
    const CHUNK: usize = 256;
}

impl BlockChain {
    //! Properties

    /// Gets the number of blocks that a chain of `len` bytes takes.
    ///
    /// # Note
    /// - A chain of no bytes takes one block, so every chain has a first block.
    pub(crate) fn blocks_for(len: usize) -> usize {
        len.div_ceil(Self::PART_LEN).max(1)
    }
}

impl BlockChain {
    //! Write

    /// Writes the `bytes` to the `blocks` of the `file`, in order.
    ///
    /// # Note
    /// - The chain starts at the first of the `blocks`.
    /// - The blocks aren't durable until the file is synced.
    ///
    /// # Panics
    /// - If there aren't as many `blocks` as the bytes take.
    pub(crate) async fn write<F: BlockFile>(
        file: &F,
        blocks: &[BlockId],
        bytes: &[u8],
    ) -> Result<(), Error> {
        debug_assert_eq!(blocks.len(), Self::blocks_for(bytes.len()));

        let mut start: usize = 0;
        for run in blocks.chunk_by(|block, next| next.index() == block.index() + 1) {
            for chunk in run.chunks(Self::CHUNK) {
                let buffer: BlockBuf = Self::chunk(blocks, start, chunk.len(), bytes);
                file.write(chunk[0], buffer).await?;
                start += chunk.len();
            }
        }
        Ok(())
    }

    /// Makes the `len` blocks of the chain from the one at `start` in the `blocks` on.
    fn chunk(blocks: &[BlockId], start: usize, len: usize, bytes: &[u8]) -> BlockBuf {
        let mut buffer: BlockBuf = BlockBuf::new(len);
        let chunks: ChunksExactMut<u8> =
            buffer.as_bytes_mut().chunks_exact_mut(BlockBuf::BLOCK_SIZE);
        for (place, block) in (start..).zip(chunks) {
            let part_start: usize = (place * Self::PART_LEN).min(bytes.len());
            let part_end: usize = (part_start + Self::PART_LEN).min(bytes.len());
            let next: u64 = blocks.get(place + 1).map_or(Self::END, |next| next.index());
            Self::fill(block, next, &bytes[part_start..part_end]);
        }
        buffer
    }

    /// Fills the `block` with the `part`, and names the `next` block.
    fn fill(block: &mut [u8], next: u64, part: &[u8]) {
        block[Self::MARK_AT..Self::NEXT_AT].copy_from_slice(&Self::MARK);
        block[Self::NEXT_AT..Self::LEN_AT].copy_from_slice(&next.to_le_bytes());
        let len: [u8; 4] = (part.len() as u32).to_le_bytes();
        block[Self::LEN_AT..Self::PART_AT].copy_from_slice(&len);
        block[Self::PART_AT..Self::PART_AT + part.len()].copy_from_slice(part);
        let checksum: u32 = crc32c::crc32c(&block[Self::MARK_AT..]);
        block[..Self::MARK_AT].copy_from_slice(&checksum.to_le_bytes());
    }
}

impl BlockChain {
    //! Read

    /// Reads the chain that starts at the `first` block of the `file`.
    ///
    /// # Note
    /// - It gives the chain's bytes, and its blocks in order.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the chain isn't whole, or leaves the file, or loops.
    pub(crate) async fn read<F: BlockFile>(
        file: &F,
        first: BlockId,
    ) -> Result<(Vec<u8>, Vec<BlockId>), Error> {
        let mut bytes: Vec<u8> = Vec::default();
        let mut blocks: Vec<BlockId> = Vec::default();
        let mut seen: HashSet<BlockId> = HashSet::default();
        let mut buffer: BlockBuf = BlockBuf::new(1);
        let mut next: u64 = first.index();
        while next != Self::END {
            if next > BlockId::MAX_INDEX {
                return Err(Error::Corrupt);
            }
            let id: BlockId = BlockId::new(next);
            if !blocks.is_empty() {
                if seen.is_empty() {
                    seen.insert(blocks[0]);
                }
                if !seen.insert(id) {
                    return Err(Error::Corrupt);
                }
            }
            blocks.push(id);
            buffer = match file.read(id, buffer).await {
                Ok(buffer) => buffer,
                Err(Error::Io {
                    kind: ErrorKind::UnexpectedEof,
                    ..
                }) => return Err(Error::Corrupt),
                Err(error) => return Err(error),
            };
            next = Self::part(buffer.as_bytes(), &mut bytes).ok_or(Error::Corrupt)?;
        }
        Ok((bytes, blocks))
    }

    /// Appends the part of the `block` to the `bytes`, and gives the next block.
    ///
    /// # Note
    /// - It gives `None` if the block isn't a whole block of a chain.
    fn part(block: &[u8], bytes: &mut Vec<u8>) -> Option<u64> {
        let (checksum, rest): (&[u8; 4], &[u8]) = block.split_first_chunk()?;
        let (mark, rest): (&[u8; 4], &[u8]) = rest.split_first_chunk()?;
        let (next, rest): (&[u8; 8], &[u8]) = rest.split_first_chunk()?;
        let (len, part): (&[u8; 4], &[u8]) = rest.split_first_chunk()?;
        let whole: bool = crc32c::crc32c(&block[Self::MARK_AT..]) == u32::from_le_bytes(*checksum);
        let len: usize = u32::from_le_bytes(*len) as usize;
        if !whole || *mark != Self::MARK || len > part.len() {
            return None;
        }
        bytes.extend_from_slice(&part[..len]);
        Some(u64::from_le_bytes(*next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{FaultFile, MemoryFile};
    use crate::store::suite::block_on;

    /// Makes the `len` bytes that the `seed` picks.
    fn bytes(seed: u64, len: usize) -> Vec<u8> {
        let mixed = |index: usize| (index as u64 ^ seed).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56;
        (0..len).map(|index| mixed(index) as u8).collect()
    }

    /// Gets the blocks with the `indexes`.
    fn blocks(indexes: impl IntoIterator<Item = u64>) -> Vec<BlockId> {
        indexes.into_iter().map(BlockId::new).collect()
    }

    /// Writes the `bytes` to the blocks from the `first` on, and gives the blocks.
    fn write(file: &MemoryFile, first: u64, bytes: &[u8]) -> Vec<BlockId> {
        let count: u64 = BlockChain::blocks_for(bytes.len()) as u64;
        let blocks: Vec<BlockId> = blocks(first..first + count);
        block_on(BlockChain::write(file, &blocks, bytes)).unwrap();
        blocks
    }

    /// Changes the byte at the `at` offset of the `block`.
    fn change(file: &MemoryFile, block: BlockId, at: usize) {
        let mut buffer: BlockBuf = block_on(file.read(block, BlockBuf::new(1))).unwrap();
        buffer.as_bytes_mut()[at] ^= 1;
        block_on(file.write(block, buffer)).unwrap();
    }

    /// Names the `next` block in the `block`, with a whole checksum.
    fn link(file: &MemoryFile, block: BlockId, next: u64) {
        let mut buffer: BlockBuf = block_on(file.read(block, BlockBuf::new(1))).unwrap();
        let bytes: &mut [u8] = buffer.as_bytes_mut();
        let len: [u8; 4] = *bytes[BlockChain::LEN_AT..].first_chunk().unwrap();
        let at: usize = BlockChain::PART_AT;
        let part: Vec<u8> = bytes[at..at + u32::from_le_bytes(len) as usize].to_vec();
        BlockChain::fill(bytes, next, &part);
        block_on(file.write(block, buffer)).unwrap();
    }

    #[test]
    fn blocks_for() {
        let part: usize = BlockChain::PART_LEN;
        assert_eq!(part, 4076);
        let test_cases: &[(usize, usize)] = &[(0, 1), (1, 1), (part, 1), (part + 1, 2)];
        for (len, expected) in test_cases {
            assert_eq!(BlockChain::blocks_for(*len), *expected, "len: {len}");
        }
    }

    #[test]
    fn write_then_read() {
        let part: usize = BlockChain::PART_LEN;
        for len in [0, 1, part - 1, part, part + 1, 2 * part, 300 * part] {
            let file: MemoryFile = MemoryFile::new();
            let bytes: Vec<u8> = bytes(len as u64, len);
            let written: Vec<BlockId> = write(&file, 2, &bytes);
            let read = block_on(BlockChain::read(&file, written[0]));
            assert_eq!(read, Ok((bytes, written)), "len: {len}");
        }
    }

    #[test]
    fn write_in_any_order() {
        let file: MemoryFile = MemoryFile::new();
        let bytes: Vec<u8> = bytes(6, 5 * BlockChain::PART_LEN);
        let scattered: Vec<BlockId> = blocks([7, 3, 4, 5, 1]);
        block_on(BlockChain::write(&file, &scattered, &bytes)).unwrap();
        let read = block_on(BlockChain::read(&file, scattered[0]));
        assert_eq!(read, Ok((bytes, scattered)));
    }

    #[test]
    fn write_runs() {
        let file: FaultFile = FaultFile::new();
        let bytes: Vec<u8> = bytes(7, 600 * BlockChain::PART_LEN);
        let scattered: Vec<BlockId> = blocks((0..300).chain(400..700));
        block_on(BlockChain::write(&file, &scattered, &bytes)).unwrap();
        assert_eq!(file.ops(), 4);
        let read = block_on(BlockChain::read(&file, scattered[0]));
        assert_eq!(read, Ok((bytes, scattered)));
    }

    #[test]
    fn read_broken_chains() {
        let file: MemoryFile = MemoryFile::new();
        let written: Vec<BlockId> = write(&file, 2, &bytes(8, 3 * BlockChain::PART_LEN));
        let read = || block_on(BlockChain::read(&file, written[0]));
        assert!(read().is_ok());
        change(&file, written[1], 100);
        assert_eq!(read(), Err(Error::Corrupt));
        change(&file, written[1], 100);
        link(&file, written[2], written[0].index());
        assert_eq!(read(), Err(Error::Corrupt));
        link(&file, written[2], 5);
        assert_eq!(read(), Err(Error::Corrupt));
        let zeros = block_on(BlockChain::read(&file, BlockId::new(0)));
        assert_eq!(zeros, Err(Error::Corrupt));
    }
}
