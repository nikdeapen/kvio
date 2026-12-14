use crate::disk::{BlockBuf, BlockFile, BlockId, Encoding, StoreHeader};
use crate::{Buffers, Error};
use std::borrow::Cow;
use std::io::ErrorKind;

/// Where a large value of a [Tree](crate::disk::Tree) is in a file: a run of blocks of its own.
///
/// # Note
/// - The run's bytes fill the blocks from the first one on. The rest of the last block is zeros.
/// - The bytes are the value, or the value compressed with LZ4 if the run is compressed.
/// - Compressed bytes start with the value's length, as 4 bytes little-endian.
/// - The length and the checksum are of the bytes. The checksum is their crc32c.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct ValueRun {
    first: BlockId,
    len: u64,
    checksum: u32,
    is_compressed: bool,
}

impl ValueRun {
    //! Constants

    /// The length of an encoded run: its first block, the length of its bytes, then its checksum.
    pub(crate) const ENCODED_LEN: usize = 20;

    /// The most bytes that LZ4 makes from one compressed byte, so a longer stated value is corrupt.
    #[cfg(feature = "lz4")]
    const MAX_RATIO: u64 = 255;
}

impl ValueRun {
    //! Construction

    /// Creates the [ValueRun] of the `value`, from the `first` block on, without compression.
    #[cfg(test)]
    pub(crate) fn new(first: BlockId, value: &[u8]) -> Self {
        Self::of_bytes(first, value, false)
    }

    /// Creates the [ValueRun] of the run's `bytes`, from the `first` block on.
    ///
    /// # Note
    /// - The bytes are the value compressed with LZ4 if `is_compressed` is set. See [ValueRun::bytes_of].
    pub(crate) fn of_bytes(first: BlockId, bytes: &[u8], is_compressed: bool) -> Self {
        Self {
            first,
            len: bytes.len() as u64,
            checksum: crc32c::crc32c(bytes),
            is_compressed,
        }
    }

    /// Gets the run with the same bytes from the `first` block on.
    pub(crate) fn moved_to(self, first: BlockId) -> Self {
        Self { first, ..self }
    }

    /// Marks the run as compressed.
    pub(crate) fn to_compressed(self) -> Self {
        Self {
            is_compressed: true,
            ..self
        }
    }
}

impl ValueRun {
    //! Compression

    /// Gets the bytes of a run of the `value`, and whether they are compressed.
    ///
    /// # Note
    /// - It compresses with LZ4 if `compress` is set and the compressed bytes take fewer blocks.
    /// - Without the `lz4` feature it doesn't compress.
    pub(crate) fn bytes_of(value: &[u8], compress: bool) -> (Cow<'_, [u8]>, bool) {
        #[cfg(feature = "lz4")]
        if compress && u32::try_from(value.len()).is_ok() {
            let compressed: Vec<u8> = lz4_flex::block::compress_prepend_size(value);
            let blocks: u64 = Self::blocks_for(compressed.len() as u64);
            if blocks < Self::blocks_for(value.len() as u64) {
                return (Cow::Owned(compressed), true);
            }
        }
        #[cfg(not(feature = "lz4"))]
        let _ = compress;
        (Cow::Borrowed(value), false)
    }

    /// Sets the `value` buffer to the value of the run's `bytes`.
    ///
    /// # Note
    /// - The buffer is left as it was if it fails.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the compressed bytes don't hold a value.
    /// - [Error::UnknownFormat] if they are compressed, and the `lz4` feature is off.
    fn set_value(&self, bytes: &[u8], value: &mut Vec<u8>) -> Result<(), Error> {
        if !self.is_compressed {
            Buffers::set_bytes(value, Some(bytes));
            return Ok(());
        }
        #[cfg(feature = "lz4")]
        return Self::decompress(bytes, value);
        #[cfg(not(feature = "lz4"))]
        Err(Error::UnknownFormat)
    }

    /// Sets the `value` buffer to the value of the compressed `bytes`.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the bytes don't hold a value.
    #[cfg(feature = "lz4")]
    fn decompress(bytes: &[u8], value: &mut Vec<u8>) -> Result<(), Error> {
        let (len, compressed): (&[u8; 4], &[u8]) =
            bytes.split_first_chunk().ok_or(Error::Corrupt)?;
        let len: u64 = u32::from_le_bytes(*len) as u64;
        if len > (compressed.len() as u64).saturating_mul(Self::MAX_RATIO) {
            return Err(Error::Corrupt);
        }
        let mut decompressed: Vec<u8> = vec![0; len as usize];
        match lz4_flex::block::decompress_into(compressed, &mut decompressed) {
            Ok(written) if written as u64 == len => {
                *value = decompressed;
                Ok(())
            }
            _ => Err(Error::Corrupt),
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

    /// Gets the length of the run's bytes.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Checks whether the run's bytes are the value compressed.
    pub(crate) fn is_compressed(&self) -> bool {
        self.is_compressed
    }

    /// Gets the blocks.
    pub(crate) fn blocks(&self) -> Vec<BlockId> {
        self.first.run(Self::blocks_for(self.len))
    }

    /// Checks whether the run is the one of the `value`.
    pub(crate) fn is_of(&self, value: &[u8]) -> bool {
        let (bytes, is_compressed): (Cow<'_, [u8]>, bool) =
            Self::bytes_of(value, self.is_compressed);
        *self == Self::of_bytes(self.first, &bytes, is_compressed)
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
    /// - The run isn't compressed. See [ValueRun::to_compressed].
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
            is_compressed: false,
        })
    }
}

impl ValueRun {
    //! Read & Write

    /// Writes the run's `bytes` to the blocks of the `file`.
    ///
    /// # Note
    /// - The blocks aren't durable until the file is synced.
    ///
    /// # Panics
    /// - If the `bytes` aren't the ones of the run.
    pub(crate) async fn write(&self, file: &impl BlockFile, bytes: &[u8]) -> Result<(), Error> {
        debug_assert!(*self == Self::of_bytes(self.first, bytes, self.is_compressed));

        let mut buffer: BlockBuf = BlockBuf::new(Self::blocks_for(self.len) as usize);
        buffer.as_bytes_mut()[..bytes.len()].copy_from_slice(bytes);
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
    /// - [Error::UnknownFormat] if the run is compressed, and the `lz4` feature is off.
    pub(crate) async fn read(
        &self,
        file: &impl BlockFile,
        value: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let buffer: BlockBuf = self.read_blocks(file).await?;
        self.set_value(&buffer.as_bytes()[..self.len as usize], value)
    }

    /// Reads the run's bytes from the blocks of the `file` into the `bytes` buffer.
    ///
    /// # Note
    /// - The buffer is left as it was if the read fails.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the blocks go past the end of the file, or don't hold the bytes.
    pub(crate) async fn read_bytes(
        &self,
        file: &impl BlockFile,
        bytes: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let buffer: BlockBuf = self.read_blocks(file).await?;
        Buffers::set_bytes(bytes, Some(&buffer.as_bytes()[..self.len as usize]));
        Ok(())
    }

    /// Reads the blocks of the run from the `file`, and checks the checksum of its bytes.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the blocks go past the end of the file, or don't hold the bytes.
    async fn read_blocks(&self, file: &impl BlockFile) -> Result<BlockBuf, Error> {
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
        if crc32c::crc32c(&buffer.as_bytes()[..len]) != self.checksum {
            return Err(Error::Corrupt);
        }
        Ok(buffer)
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

    /// Makes a value of the `len` that compresses well.
    fn repeating(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 7) as u8).collect()
    }

    #[test]
    fn bytes_of_a_value_without_compression_are_the_value() {
        let value: Vec<u8> = repeating(9000);
        let (bytes, is_compressed): (Cow<'_, [u8]>, bool) = ValueRun::bytes_of(&value, false);
        assert_eq!((bytes.as_ref(), is_compressed), (value.as_slice(), false));
    }

    #[cfg(not(feature = "lz4"))]
    #[test]
    fn a_compressed_value_needs_the_lz4_feature() {
        let file: MemoryFile = MemoryFile::new();
        let run: ValueRun = ValueRun::of_bytes(BlockId::new(0), &[1; 5000], true);
        block_on(run.write(&file, &[1; 5000])).unwrap();
        let mut buffer: Vec<u8> = b"old".to_vec();
        assert_eq!(
            block_on(run.read(&file, &mut buffer)),
            Err(Error::UnknownFormat)
        );
        assert_eq!(buffer, b"old");
        assert_eq!(block_on(run.read_bytes(&file, &mut buffer)), Ok(()));
        assert_eq!(buffer, [1; 5000]);
    }

    #[cfg(feature = "lz4")]
    #[test]
    fn bytes_of_a_value_are_compressed_if_that_saves_a_block() {
        let mut random: u64 = 7;
        let noise: Vec<u8> = (0..9000)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random as u8
            })
            .collect();
        let test_cases: [(Vec<u8>, bool); 3] = [
            (repeating(9000), true),
            (noise, false),
            (repeating(4096), false),
        ];
        for (value, expected) in test_cases {
            let (bytes, is_compressed): (Cow<'_, [u8]>, bool) = ValueRun::bytes_of(&value, true);
            assert_eq!(is_compressed, expected, "len: {}", value.len());
            let run: ValueRun = ValueRun::of_bytes(BlockId::new(2), &bytes, is_compressed);
            assert!(run.is_of(&value), "len: {}", value.len());
            assert!(!run.is_of(&value[1..]), "len: {}", value.len());
        }
    }

    #[cfg(feature = "lz4")]
    #[test]
    fn read_a_compressed_value() {
        let file: MemoryFile = MemoryFile::new();
        let value: Vec<u8> = repeating(40_000);
        let (bytes, is_compressed): (Cow<'_, [u8]>, bool) = ValueRun::bytes_of(&value, true);
        let run: ValueRun = ValueRun::of_bytes(BlockId::new(2), &bytes, is_compressed);
        assert!(is_compressed && run.blocks().len() == 1);
        block_on(run.write(&file, &bytes)).unwrap();
        let mut buffer: Vec<u8> = b"old".to_vec();
        assert_eq!(block_on(run.read(&file, &mut buffer)), Ok(()));
        assert_eq!(buffer, value);
        assert_eq!(block_on(run.read_bytes(&file, &mut buffer)), Ok(()));
        assert_eq!(buffer, bytes.as_ref());
    }

    #[cfg(feature = "lz4")]
    #[test]
    fn read_a_broken_compressed_value() {
        let compressed: Vec<u8> = lz4_flex::block::compress_prepend_size(&repeating(40_000));
        let mut too_long: Vec<u8> = compressed.clone();
        too_long[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut too_short: Vec<u8> = compressed.clone();
        too_short[..4].copy_from_slice(&100u32.to_le_bytes());
        let mut broken: Vec<u8> = compressed.clone();
        broken.truncate(broken.len() / 2);
        let test_cases: [(&str, &[u8]); 4] = [
            ("no length", &[1, 2, 3]),
            ("too long", &too_long),
            ("too short", &too_short),
            ("broken", &broken),
        ];
        for (name, bytes) in test_cases {
            let file: MemoryFile = MemoryFile::new();
            let run: ValueRun = ValueRun::of_bytes(BlockId::new(0), bytes, true);
            block_on(run.write(&file, bytes)).unwrap();
            let mut buffer: Vec<u8> = b"old".to_vec();
            assert_eq!(
                block_on(run.read(&file, &mut buffer)),
                Err(Error::Corrupt),
                "{name}"
            );
            assert_eq!(buffer, b"old", "{name}");
        }
    }

    #[test]
    fn a_moved_run_keeps_its_bytes() {
        let run: ValueRun = ValueRun::of_bytes(BlockId::new(2), &[1; 5000], true);
        let moved: ValueRun = run.moved_to(BlockId::new(9));
        assert_eq!(moved, ValueRun::of_bytes(BlockId::new(9), &[1; 5000], true));
    }
}
