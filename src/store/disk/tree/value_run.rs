use crate::disk::{BlockBuf, BlockFile, BlockId, Encoding, StoreHeader};
use crate::{Buffers, Error};
use std::io::ErrorKind;

/// Where a large value of a [Tree](crate::disk::Tree) is in a file: a run of blocks of its own.
///
/// # Note
/// - The value fills the blocks from the first one on. The rest of the last block is zeros.
/// - The checksum is the crc32c of the value.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct ValueRun {
    first: BlockId,
    len: u64,
    checksum: u32,
}

impl ValueRun {
    //! Constants

    /// The length of an encoded run: its first block, the value's length, then its checksum.
    pub(crate) const ENCODED_LEN: usize = 20;
}

impl ValueRun {
    //! Construction

    /// Creates the [ValueRun] of the `value`, from the `first` block on.
    pub(crate) fn new(first: BlockId, value: &[u8]) -> Self {
        Self {
            first,
            len: value.len() as u64,
            checksum: crc32c::crc32c(value),
        }
    }
}

impl ValueRun {
    //! Properties

    /// Gets the number of blocks that a value of `len` bytes takes.
    pub(crate) fn blocks_for(len: u64) -> u64 {
        len.div_ceil(BlockBuf::BLOCK_SIZE as u64)
    }

    /// Gets the first block of the run.
    pub(crate) fn first(self) -> BlockId {
        self.first
    }

    /// Gets the length of the value.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Gets the blocks.
    pub(crate) fn blocks(&self) -> Vec<BlockId> {
        self.first.run(Self::blocks_for(self.len))
    }

    /// Checks whether the run is the one of the `value`.
    pub(crate) fn is_of(&self, value: &[u8]) -> bool {
        *self == Self::new(self.first, value)
    }
}

impl ValueRun {
    //! Encoding

    /// Appends the encoded run to the `buffer`.
    pub(crate) fn encode(&self, buffer: &mut Vec<u8>) {
        Encoding::put_number(buffer, self.first.index());
        Encoding::put_number(buffer, self.len);
        buffer.extend_from_slice(&self.checksum.to_le_bytes());
    }

    /// Takes an encoded run from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole run, or one that a file can't have.
    pub(crate) fn decode(bytes: &mut &[u8]) -> Option<Self> {
        let first: u64 = Encoding::take_number(bytes)?;
        let len: u64 = Encoding::take_number(bytes)?;
        let (checksum, rest): (&[u8; 4], &[u8]) = bytes.split_first_chunk()?;
        *bytes = rest;
        let count: u64 = Self::blocks_for(len);
        let end: u64 = first.checked_add(count)?;
        if !(StoreHeader::END..=BlockId::MAX_INDEX).contains(&first)
            || end > BlockId::MAX_INDEX + 1
            || usize::try_from(len).is_err()
            || usize::try_from(count).is_err()
        {
            return None;
        }
        Some(Self {
            first: BlockId::new(first),
            len,
            checksum: u32::from_le_bytes(*checksum),
        })
    }
}

impl ValueRun {
    //! Read & Write

    /// Writes the `value` to the blocks of the `file`.
    ///
    /// # Note
    /// - The blocks aren't durable until the file is synced.
    ///
    /// # Panics
    /// - If the `value` isn't the one of the run.
    pub(crate) async fn write(&self, file: &impl BlockFile, value: &[u8]) -> Result<(), Error> {
        debug_assert!(self.is_of(value));

        let mut buffer: BlockBuf = BlockBuf::new(Self::blocks_for(self.len) as usize);
        buffer.as_bytes_mut()[..value.len()].copy_from_slice(value);
        file.write(self.first, buffer).await?;
        Ok(())
    }

    /// Reads the value from the blocks of the `file` into the `value` buffer.
    ///
    /// # Note
    /// - The buffer is left as it was if the read fails.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the blocks go past the end of the file, or don't hold the value.
    pub(crate) async fn read(
        &self,
        file: &impl BlockFile,
        value: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let count: u64 = Self::blocks_for(self.len);
        let (Ok(blocks), Ok(len)) = (usize::try_from(count), usize::try_from(self.len)) else {
            return Err(Error::Corrupt);
        };
        let end: Option<u64> = self.first.index().checked_add(count);
        if end.is_none_or(|end| end > BlockId::MAX_INDEX + 1) {
            return Err(Error::Corrupt);
        }
        // Check file length before allocating large buffers to prevent OOM on corrupt runs.
        if blocks > 16 {
            let file_blocks: u64 = file.blocks().await?;
            if end.is_none_or(|end| end > file_blocks) {
                return Err(Error::Corrupt);
            }
        }
        let buffer: BlockBuf = match file.read(self.first, BlockBuf::new(blocks)).await {
            Ok(buffer) => buffer,
            Err(Error::Io {
                kind: ErrorKind::UnexpectedEof,
                ..
            }) => return Err(Error::Corrupt),
            Err(error) => return Err(error),
        };
        let bytes: &[u8] = &buffer.as_bytes()[..len];
        if crc32c::crc32c(bytes) != self.checksum {
            return Err(Error::Corrupt);
        }
        Buffers::set_bytes(value, Some(bytes));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{CrashWrite, MemoryFile};
    use crate::store::suite::block_on;

    #[test]
    fn encode_then_decode() {
        let run: ValueRun = ValueRun::new(BlockId::new(7), &[3; 5000]);
        let mut buffer: Vec<u8> = Vec::default();
        run.encode(&mut buffer);
        assert_eq!(buffer.len(), ValueRun::ENCODED_LEN);
        buffer.push(9);
        let mut rest: &[u8] = &buffer;
        assert_eq!(ValueRun::decode(&mut rest), Some(run));
        assert_eq!(rest, [9]);
        assert_eq!(run.blocks(), BlockId::new(7).run(2));
        for len in 0..ValueRun::ENCODED_LEN {
            assert_eq!(ValueRun::decode(&mut &buffer[..len]), None, "len: {len}");
        }
    }

    #[test]
    fn decode_a_run_past_the_last_block() {
        let test_cases: &[(u64, u64, bool)] = &[
            (0, 4096, false),
            (1, 4096, false),
            (StoreHeader::END, 4096, true),
            (BlockId::MAX_INDEX, 4096, true),
            (BlockId::MAX_INDEX, 4097, false),
            (BlockId::MAX_INDEX + 1, 1, false),
            (u64::MAX, u64::MAX, false),
        ];
        for (first, len, expected) in test_cases {
            let mut buffer: Vec<u8> = Vec::default();
            Encoding::put_number(&mut buffer, *first);
            Encoding::put_number(&mut buffer, *len);
            buffer.extend_from_slice(&[0; 4]);
            let decoded: Option<ValueRun> = ValueRun::decode(&mut &buffer[..]);
            assert_eq!(decoded.is_some(), *expected, "first: {first}, len: {len}");
        }
    }

    #[test]
    fn read_a_written_value() {
        let file: MemoryFile = MemoryFile::new();
        let value: Vec<u8> = (0..9000).map(|index| index as u8).collect();
        let run: ValueRun = ValueRun::new(BlockId::new(2), &value);
        block_on(run.write(&file, &value)).unwrap();
        block_on(file.sync()).unwrap();
        let synced: MemoryFile = file.crash(|_| CrashWrite::Lost);
        assert_eq!(block_on(file.blocks()), Ok(5));
        let mut buffer: Vec<u8> = b"old".to_vec();
        assert_eq!(block_on(run.read(&synced, &mut buffer)), Ok(()));
        assert_eq!(buffer, value);
    }

    #[test]
    fn is_of() {
        let run: ValueRun = ValueRun::new(BlockId::new(2), &[1; 5000]);
        let test_cases: &[(&[u8], bool)] =
            &[(&[1; 5000], true), (&[1; 4999], false), (&[2; 5000], false)];
        for (value, expected) in test_cases {
            assert_eq!(
                run.is_of(value),
                *expected,
                "len: {}, first: {}",
                value.len(),
                value[0]
            );
        }
    }

    #[test]
    fn read_a_broken_value() {
        let file: MemoryFile = MemoryFile::new();
        let run: ValueRun = ValueRun::new(BlockId::new(0), &[1; 5000]);
        block_on(run.write(&file, &[1; 5000])).unwrap();
        let other: ValueRun = ValueRun::new(BlockId::new(0), &[2; 5000]);
        let past: ValueRun = ValueRun::new(BlockId::new(1), &[1; 5000]);
        for (name, run) in [("other value", other), ("past the end", past)] {
            let mut buffer: Vec<u8> = b"old".to_vec();
            let read: Result<(), Error> = block_on(run.read(&file, &mut buffer));
            assert_eq!(read, Err(Error::Corrupt), "case: {name}");
            assert_eq!(buffer, b"old", "case: {name}");
        }
    }
}
