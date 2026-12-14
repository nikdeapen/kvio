use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId, Encoding, LogPosition, LogSegment};

/// The header of a store's file, which names its tree's root page, its free-block map and its log.
///
/// # Note
/// - A file has two places for its header, in its first two blocks. A header's number picks one.
/// - So a new header never overwrites the one before it, and a crash can only tear the new one.
/// - The file's header is the whole one with the greater number.
/// - A dropped checkpoint can still write its header until a later sync drains in-flight writes.
/// - The next checkpoint syncs its pages first, then reuses that slot with a higher number
///   (`+= PLACES`) so it never overwrites the other known-durable slot or ties the dropped header.
#[must_use]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct StoreHeader {
    /// The number of the header. Each new header has the next one.
    pub(crate) number: u64,

    /// The sequence number of the last commit in the tree.
    pub(crate) sequence: u64,

    /// The first block of the tree's root page.
    pub(crate) root: BlockId,

    /// The first block of the last part of the map of the free blocks.
    pub(crate) map: BlockId,

    /// The position in the log where a replay starts.
    ///
    /// # Note
    /// - The replay skips the records that the tree has.
    pub(crate) log: LogPosition,

    /// The salt of the log.
    pub(crate) salt: u64,
}

impl StoreHeader {
    //! Constants

    /// The block after the places of the header.
    pub(crate) const END: u64 = Self::PLACES;

    /// The number of places of the header.
    pub(crate) const PLACES: u64 = 2;

    /// The mark at the start of a header.
    const MARK: [u8; 4] = *b"kvio";

    /// The version of the file's format.
    const VERSION: u32 = 5;

    /// The length of a header without its checksum.
    const LEN: usize = 8 + 8 * 8;
}

impl StoreHeader {
    //! Properties

    /// Gets the block that the header goes in.
    pub(crate) fn place(&self) -> BlockId {
        BlockId::new(self.number % Self::PLACES)
    }
}

impl StoreHeader {
    //! Read & Write

    /// Reads the header of the `file`.
    ///
    /// # Errors
    /// - [Error::UnknownFormat] if neither place has a whole header.
    pub(crate) async fn read(file: &impl BlockFile) -> Result<Self, Error> {
        if file.blocks().await? < Self::PLACES {
            return Err(Error::UnknownFormat);
        }
        let buffer: BlockBuf = BlockBuf::new(Self::PLACES as usize);
        let buffer: BlockBuf = file.read(BlockId::new(0), buffer).await?;
        let (places, _) = buffer.as_bytes().as_chunks::<{ BlockBuf::BLOCK_SIZE }>();
        let headers = places
            .iter()
            .zip(0..)
            .filter_map(|(block, place)| Self::decode(block, place));
        headers
            .max_by_key(|header| header.number)
            .ok_or(Error::UnknownFormat)
    }

    /// Writes the header to its place in the `file`, and syncs it.
    pub(crate) async fn write(&self, file: &impl BlockFile) -> Result<(), Error> {
        let mut buffer: BlockBuf = BlockBuf::new(1);
        let bytes: Vec<u8> = self.encode();
        buffer.as_bytes_mut()[..bytes.len()].copy_from_slice(&bytes);
        file.write(self.place(), buffer).await?;
        file.sync().await
    }
}

impl StoreHeader {
    //! Encoding

    /// Encodes the header, then its checksum.
    fn encode(&self) -> Vec<u8> {
        let mut bytes: Vec<u8> = Vec::default();
        bytes.extend_from_slice(&Self::MARK);
        bytes.extend_from_slice(&Self::VERSION.to_le_bytes());
        let numbers: [u64; 8] = [
            self.number,
            self.sequence,
            self.root.index(),
            self.map.index(),
            self.log.segment.index(),
            self.log.block,
            self.log.sequence,
            self.salt,
        ];
        for number in numbers {
            Encoding::put_number(&mut bytes, number);
        }
        let checksum: u32 = crc32c::crc32c(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    /// Decodes the header in the `block` from the `place`.
    ///
    /// # Note
    /// - It gives `None` unless the block has a whole header that belongs in the place.
    fn decode(block: &[u8], place: u64) -> Option<Self> {
        let (header, rest): (&[u8], &[u8]) = block.split_at_checked(Self::LEN)?;
        let checksum: &[u8; 4] = rest.first_chunk()?;
        if crc32c::crc32c(header) != u32::from_le_bytes(*checksum) {
            return None;
        }
        let (start, numbers): (&[u8], &[u8]) = header.split_at(8);
        let known: bool = start[..4] == Self::MARK && start[4..] == Self::VERSION.to_le_bytes();
        let header: Self = Self::decode_numbers(numbers).filter(|_| known)?;
        (header.place().index() == place).then_some(header)
    }

    /// Decodes the header's `numbers`.
    fn decode_numbers(mut numbers: &[u8]) -> Option<Self> {
        let mut number = || Encoding::take_number(&mut numbers);
        let header: Self = Self {
            number: number()?,
            sequence: number()?,
            root: Self::block(number()?)?,
            map: Self::block(number()?)?,
            log: LogPosition {
                segment: Self::segment(number()?)?,
                block: number()?,
                sequence: number()?,
            },
            salt: number()?,
        };
        let valid: bool = header.number <= u64::MAX / 2
            && header.sequence <= u64::MAX / 2
            && header.log.sequence <= header.sequence
            && header
                .log
                .block
                .checked_add(1)
                .and_then(|block| block.checked_mul(BlockBuf::BLOCK_SIZE as u64))
                .is_some();
        valid.then_some(header)
    }

    /// Gets the block with the `index`, if a file can have it past the header.
    fn block(index: u64) -> Option<BlockId> {
        (Self::END..=BlockId::MAX_INDEX)
            .contains(&index)
            .then(|| BlockId::new(index))
    }

    /// Gets the first block of a log segment with the `index`, if the whole segment fits.
    fn segment(index: u64) -> Option<BlockId> {
        let end: u64 = index.checked_add(LogSegment::BLOCKS)?;
        (index >= Self::END && end <= BlockId::MAX_INDEX + 1).then(|| BlockId::new(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{CrashWrite, MemoryFile};
    use crate::store::suite::block_on;

    /// Makes the header with the `number`, and other numbers that follow from it.
    fn header(number: u64) -> StoreHeader {
        StoreHeader {
            number,
            sequence: 10 * number,
            root: BlockId::new(2 + number),
            map: BlockId::new(5 + number),
            log: LogPosition {
                segment: BlockId::new(3 + number),
                block: 4 * number,
                sequence: 9 * number,
            },
            salt: 0x5A17 + number,
        }
    }

    /// Creates a file with the places of the header, and no header.
    fn new_file() -> MemoryFile {
        let file: MemoryFile = MemoryFile::new();
        block_on(file.write(BlockId::new(0), BlockBuf::new(2))).unwrap();
        block_on(file.sync()).unwrap();
        file
    }

    /// Reads the header of the `file`.
    fn read(file: &MemoryFile) -> Result<StoreHeader, Error> {
        block_on(StoreHeader::read(file))
    }

    /// Writes the header to the `file`.
    fn write(file: &MemoryFile, header: StoreHeader) {
        block_on(header.write(file)).unwrap();
    }

    /// Writes the `bytes` to the `block` of the `file`, padded with zeros.
    fn write_bytes(file: &MemoryFile, block: u64, bytes: &[u8]) {
        let mut buffer: BlockBuf = BlockBuf::new(1);
        buffer.as_bytes_mut()[..bytes.len()].copy_from_slice(bytes);
        block_on(file.write(BlockId::new(block), buffer)).unwrap();
    }

    #[test]
    fn encode() {
        let bytes: Vec<u8> = header(1).encode();
        assert_eq!(bytes.len(), 76);
        assert_eq!(&bytes[..8], b"kvio\x05\0\0\0");
        assert_eq!(bytes[8..16], 1u64.to_le_bytes());
        assert_eq!(bytes[32..40], 6u64.to_le_bytes());
        assert_eq!(bytes[56..64], 9u64.to_le_bytes());
        assert_eq!(bytes[72..], crc32c::crc32c(&bytes[..72]).to_le_bytes());
    }

    #[test]
    fn decode_cases() {
        let valid: Vec<u8> = header(1).encode();
        let changed = |at: usize| -> Vec<u8> {
            let mut bytes: Vec<u8> = valid.clone();
            bytes[at] ^= 1;
            bytes
        };
        let test_cases: &[(&str, Vec<u8>, u64, bool)] = &[
            ("valid", valid.clone(), 1, true),
            ("wrong place", valid.clone(), 0, false),
            ("zeros", vec![0; 76], 0, false),
            ("short", valid[..75].to_vec(), 1, false),
            ("mark", changed(0), 1, false),
            ("version", changed(4), 1, false),
            ("number", changed(8), 1, false),
            ("checksum", changed(72), 1, false),
        ];
        for (name, bytes, place, whole) in test_cases {
            let decoded: Option<StoreHeader> = StoreHeader::decode(bytes, *place);
            assert_eq!(decoded, whole.then(|| header(1)), "case: {name}");
        }
    }

    #[test]
    fn decode_a_block_past_the_max() {
        let mut header: StoreHeader = header(0);
        header.log.segment = BlockId::new(BlockId::MAX_INDEX + 1 - LogSegment::BLOCKS);
        let mut bytes: Vec<u8> = header.encode();
        assert_eq!(StoreHeader::decode(&bytes, 0), Some(header));
        let recheck_at = |bytes: &mut [u8], at: usize, value: u64, place: u64| {
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
            let checksum: u32 = crc32c::crc32c(&bytes[..72]);
            bytes[72..].copy_from_slice(&checksum.to_le_bytes());
            StoreHeader::decode(bytes, place)
        };
        let recheck = |bytes: &mut [u8], at: usize, value: u64| recheck_at(bytes, at, value, 0);
        assert_eq!(recheck_at(&mut bytes.clone(), 8, u64::MAX, 1), None);
        assert_eq!(recheck_at(&mut bytes.clone(), 8, u64::MAX - 1, 0), None);
        assert_eq!(recheck_at(&mut bytes.clone(), 8, u64::MAX - 2, 1), None);
        assert_eq!(recheck(&mut bytes.clone(), 16, u64::MAX), None);
        assert_eq!(recheck(&mut bytes.clone(), 16, u64::MAX / 2 + 1), None);
        assert_eq!(recheck(&mut bytes.clone(), 40, u64::MAX), None);
        assert_eq!(recheck(&mut bytes.clone(), 40, BlockId::MAX_INDEX), None);
        assert_eq!(recheck(&mut bytes.clone(), 24, 0), None);
        assert_eq!(recheck(&mut bytes.clone(), 32, 1), None);
        assert_eq!(recheck(&mut bytes.clone(), 40, 1), None);
        assert_eq!(recheck(&mut bytes.clone(), 48, u64::MAX), None);
        assert_eq!(
            recheck(
                &mut bytes.clone(),
                48,
                u64::MAX / BlockBuf::BLOCK_SIZE as u64,
            ),
            None
        );
        assert_eq!(recheck(&mut bytes, 56, header.sequence + 1), None);
    }

    #[test]
    fn read_the_newest() {
        let file: MemoryFile = new_file();
        assert_eq!(read(&file), Err(Error::UnknownFormat));
        write(&file, header(0));
        assert_eq!(read(&file), Ok(header(0)));
        write(&file, header(1));
        assert_eq!(read(&file), Ok(header(1)));
        write(&file, header(2));
        assert_eq!(read(&file), Ok(header(2)));
        assert_eq!(header(2).place(), BlockId::new(0));
    }

    #[test]
    fn read_the_older_of_a_torn_write() {
        let file: MemoryFile = new_file();
        write(&file, header(4));
        write(&file, header(5));
        write_bytes(&file, 0, &header(6).encode()[..30]);
        assert_eq!(read(&file), Ok(header(5)));
    }

    #[test]
    fn read_a_lost_write() {
        let file: MemoryFile = new_file();
        write(&file, header(0));
        write_bytes(&file, 1, &header(1).encode());
        let crashed: MemoryFile = file.crash(|_| CrashWrite::Lost);
        assert_eq!(read(&crashed), Ok(header(0)));
        assert_eq!(read(&file), Ok(header(1)));
    }

    #[test]
    fn read_no_header() {
        let file: MemoryFile = MemoryFile::new();
        assert_eq!(read(&file), Err(Error::UnknownFormat));
        write_bytes(&file, 0, &header(0).encode());
        assert_eq!(read(&file), Err(Error::UnknownFormat));
        write_bytes(&file, 1, b"kvio\x01\0\0\0");
        assert_eq!(read(&file), Ok(header(0)));
        write_bytes(&file, 0, b"kvio\x01\0\0\0");
        assert_eq!(read(&file), Err(Error::UnknownFormat));
    }
}
