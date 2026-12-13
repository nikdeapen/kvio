use crate::disk::{BlockBuf, BlockId, Encoding};
use std::ops::Range;

/// The header of a segment of a log, in the segment's first block.
///
/// # Note
/// - A log is a chain of segments. A segment is its header, then blocks of records.
/// - Each header names the next segment, which the log reserves once it writes to the segment.
/// - A header has the log's salt and its segment's number, so no other segment passes for it.
/// - The header ends with the crc32c of the rest of it.
#[must_use]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct LogSegment {
    /// The salt of the log.
    pub(crate) salt: u64,

    /// The number of the segment in the log, from zero on.
    pub(crate) number: u64,

    /// The first block of the next segment.
    pub(crate) next: BlockId,
}

impl LogSegment {
    //! Constants

    /// The number of blocks of a segment.
    pub(crate) const BLOCKS: u64 = 256;

    /// The number of blocks of records in a segment.
    pub(crate) const RECORD_BLOCKS: u64 = Self::BLOCKS - 1;

    /// The mark at the start of a header.
    const MARK: [u8; 4] = *b"kvlg";

    /// The length of a header without its checksum.
    const LEN: usize = 4 + 3 * 8;
}

impl LogSegment {
    //! Blocks

    /// Gets the run of blocks of the segment that starts at the `first` block.
    pub(crate) fn run(first: BlockId) -> Range<u64> {
        first.index()..first.index() + Self::BLOCKS
    }
}

impl LogSegment {
    //! Encoding

    /// Makes the block of the header.
    pub(crate) fn to_block(self) -> BlockBuf {
        let mut bytes: Vec<u8> = Self::MARK.to_vec();
        for number in [self.salt, self.number, self.next.index()] {
            Encoding::put_number(&mut bytes, number);
        }
        let checksum: u32 = crc32c::crc32c(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        let mut block: BlockBuf = BlockBuf::new(1);
        block.as_bytes_mut()[..bytes.len()].copy_from_slice(&bytes);
        block
    }

    /// Decodes the header of the segment with the `number` in the log with the `salt`.
    ///
    /// # Note
    /// - It gives `None` unless the `block` has a whole header of that segment.
    pub(crate) fn decode(block: &[u8], salt: u64, number: u64) -> Option<Self> {
        let (header, rest): (&[u8], &[u8]) = block.split_at_checked(Self::LEN)?;
        let checksum: &[u8; 4] = rest.first_chunk()?;
        let (mark, mut numbers): (&[u8], &[u8]) = header.split_at(4);
        let whole: bool =
            crc32c::crc32c(header) == u32::from_le_bytes(*checksum) && mark == Self::MARK;
        let mut take = || Encoding::take_number(&mut numbers);
        let (found_salt, found_number, next): (u64, u64, u64) = (take()?, take()?, take()?);
        let end: u64 = next.checked_add(Self::BLOCKS)?;
        let segment: Self = Self {
            salt,
            number,
            next: (end <= BlockId::MAX_INDEX + 1).then(|| BlockId::new(next))?,
        };
        (whole && found_salt == salt && found_number == number).then_some(segment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The salt of the log.
    const SALT: u64 = 0x5A17;

    /// Makes the header of the segment with the `number`.
    fn segment(number: u64) -> LogSegment {
        LogSegment {
            salt: SALT,
            number,
            next: BlockId::new(100 + number),
        }
    }

    #[test]
    fn run() {
        assert_eq!(LogSegment::run(BlockId::new(3)), 3..259);
    }

    #[test]
    fn to_block() {
        let block: BlockBuf = segment(1).to_block();
        let bytes: &[u8] = block.as_bytes();
        assert_eq!(&bytes[..4], b"kvlg");
        assert_eq!(bytes[4..12], SALT.to_le_bytes());
        assert_eq!(bytes[12..20], 1u64.to_le_bytes());
        assert_eq!(bytes[20..28], 101u64.to_le_bytes());
        assert_eq!(bytes[28..32], crc32c::crc32c(&bytes[..28]).to_le_bytes());
        assert!(bytes[32..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn decode() {
        let block: BlockBuf = segment(1).to_block();
        let bytes: &[u8] = block.as_bytes();
        let changed = |at: usize| -> Vec<u8> {
            let mut bytes: Vec<u8> = bytes.to_vec();
            bytes[at] ^= 1;
            bytes
        };
        let test_cases: &[(&str, Vec<u8>, u64, u64, bool)] = &[
            ("valid", bytes.to_vec(), SALT, 1, true),
            ("another salt", bytes.to_vec(), SALT + 1, 1, false),
            ("another number", bytes.to_vec(), SALT, 2, false),
            ("zeros", vec![0; 4096], SALT, 1, false),
            ("short", bytes[..31].to_vec(), SALT, 1, false),
            ("mark", changed(0), SALT, 1, false),
            ("next", changed(20), SALT, 1, false),
            ("checksum", changed(28), SALT, 1, false),
        ];
        for (name, bytes, salt, number, whole) in test_cases {
            let decoded: Option<LogSegment> = LogSegment::decode(bytes, *salt, *number);
            assert_eq!(decoded, whole.then(|| segment(1)), "case: {name}");
        }
        let block: BlockBuf = LogSegment {
            salt: SALT,
            number: 1,
            next: BlockId::new(BlockId::MAX_INDEX),
        }
        .to_block();
        assert_eq!(LogSegment::decode(block.as_bytes(), SALT, 1), None);
    }
}
