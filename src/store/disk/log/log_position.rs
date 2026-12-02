use crate::disk::{BlockId, LogSegment};

/// A place in a [Log](crate::disk::Log) where a block of records starts.
#[must_use]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct LogPosition {
    /// The first block of the segment of the place.
    pub(crate) segment: BlockId,

    /// The block of records of the place, counted over the log's segments from its first one on.
    pub(crate) block: u64,

    /// The sequence number of the last record before the place.
    pub(crate) sequence: u64,
}

impl LogPosition {
    //! Properties

    /// Gets the number of the segment of the place.
    pub(crate) fn number(&self) -> u64 {
        self.block / LogSegment::RECORD_BLOCKS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number() {
        let blocks: u64 = LogSegment::RECORD_BLOCKS;
        let test_cases: &[(u64, u64)] = &[(0, 0), (blocks - 1, 0), (blocks, 1), (3 * blocks, 3)];
        for (block, expected) in test_cases {
            let position: LogPosition = LogPosition {
                segment: BlockId::new(2),
                block: *block,
                sequence: 0,
            };
            assert_eq!(position.number(), *expected, "block: {block}");
        }
    }
}
