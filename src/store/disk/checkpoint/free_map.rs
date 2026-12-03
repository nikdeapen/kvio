use crate::Error;
use crate::disk::{BlockChain, BlockFile, BlockId, BlockRuns, Encoding, StoreHeader};

/// The free blocks of a store's file once a checkpoint is on disk.
///
/// # Note
/// - The blocks from its length on are free as well. No free run ends at the length.
/// - The blocks of the log, and of the map itself, are free in it. An open takes them back.
/// - It's stored in a block chain, which the checkpoint's header names.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct FreeMap {
    /// The block after the last block in use.
    len: u64,

    free: BlockRuns,
}

impl FreeMap {
    //! Construction

    /// Creates the [FreeMap] of a file whose blocks before the `len` are in use, but the `free`.
    ///
    /// # Note
    /// - The free blocks right before the length are cut off it.
    ///
    /// # Panics
    /// - If a free block is past the length.
    pub(crate) fn new(len: u64, mut free: BlockRuns) -> Self {
        debug_assert!(free.last().is_none_or(|last| last.end <= len));

        let mut len: u64 = len;
        if let Some(last) = free.last()
            && last.end == len
        {
            free.remove(last.clone());
            len = last.start;
        }
        Self { len, free }
    }
}

impl FreeMap {
    //! Properties

    /// Gets the block after the last block in use.
    #[cfg(test)]
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Gets every free block before the length.
    #[cfg(test)]
    pub(crate) fn blocks(&self) -> Vec<BlockId> {
        self.free.runs().flatten().map(BlockId::new).collect()
    }

    /// Asserts that each block from the header's end to the length is free or `held`, not both.
    #[cfg(test)]
    pub(crate) fn assert_partition(&self, held: Vec<BlockId>) {
        let mut blocks: Vec<u64> = held.iter().map(|block| block.index()).collect();
        blocks.extend(self.free.runs().flatten());
        blocks.sort();
        let doubled = blocks.windows(2).filter(|pair| pair[0] == pair[1]);
        let doubled: Vec<u64> = doubled.map(|pair| pair[0]).collect();
        let range = StoreHeader::END..self.len;
        let missing = range
            .clone()
            .filter(|block| blocks.binary_search(block).is_err());
        let missing: Vec<u64> = missing.collect();
        let past: Vec<u64> = blocks
            .extract_if(.., |block| !range.contains(block))
            .collect();
        let found: [Vec<u64>; 3] = [doubled, missing, past];
        assert_eq!(
            found,
            [vec![], vec![], vec![]],
            "doubled, missing, past {range:?}"
        );
    }
}

impl FreeMap {
    //! Conversion

    /// Converts the map into its length and its free blocks.
    pub(crate) fn into_parts(self) -> (u64, BlockRuns) {
        (self.len, self.free)
    }
}

impl FreeMap {
    //! Read

    /// Reads the map that starts at the `first` block of the `file`, and gives it with its blocks.
    ///
    /// # Errors
    /// - [BlockChain::CORRUPT] if the map isn't whole.
    pub(crate) async fn read(
        file: &impl BlockFile,
        first: BlockId,
    ) -> Result<(Self, Vec<BlockId>), Error> {
        let (bytes, blocks): (Vec<u8>, Vec<BlockId>) = BlockChain::read(file, first).await?;
        let map: Self = Self::decode(&bytes).ok_or(BlockChain::CORRUPT)?;
        Ok((map, blocks))
    }
}

impl FreeMap {
    //! Encoding

    /// Encodes the map.
    ///
    /// # Note
    /// - It's the length, the number of free runs, then each run's first block and the one after.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes: Vec<u8> = Vec::default();
        Encoding::put_number(&mut bytes, self.len);
        Encoding::put_number(&mut bytes, self.free.len() as u64);
        for run in self.free.runs() {
            Encoding::put_number(&mut bytes, run.start);
            Encoding::put_number(&mut bytes, run.end);
        }
        bytes
    }

    /// Decodes the map in the `bytes`.
    ///
    /// # Note
    /// - It gives `None` unless the bytes are a whole map that a file can have.
    /// - Its runs must rise, not touch, and be between the header and the length.
    fn decode(mut bytes: &[u8]) -> Option<Self> {
        let bytes: &mut &[u8] = &mut bytes;
        let len: u64 = Encoding::take_number(bytes)?;
        let count: u64 = Encoding::take_number(bytes)?;
        let mut free: BlockRuns = BlockRuns::default();
        let mut low: u64 = StoreHeader::END;
        for _ in 0..count {
            let (start, end): (u64, u64) =
                (Encoding::take_number(bytes)?, Encoding::take_number(bytes)?);
            if start < low || start >= end || end >= len {
                return None;
            }
            free.insert(start..end);
            low = end + 1;
        }
        let is_whole: bool = bytes.is_empty() && len <= BlockId::MAX_INDEX + 1;
        is_whole.then_some(Self { len, free })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryFile;
    use crate::store::suite::block_on;

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    /// Makes the map of the file with the `len` and the `free` runs.
    fn map(len: u64, free: &[Run]) -> FreeMap {
        let mut runs: BlockRuns = BlockRuns::default();
        for (start, end) in free {
            runs.insert(*start..*end);
        }
        FreeMap::new(len, runs)
    }

    #[test]
    fn new_cuts_the_free_end_off() {
        let test_cases: &[(&[Run], u64, &[u64])] = &[
            (&[], 10, &[]),
            (&[(3, 5)], 10, &[3, 4]),
            (&[(3, 5), (7, 10)], 7, &[3, 4]),
            (&[(2, 10)], 2, &[]),
        ];
        for (free, len, blocks) in test_cases {
            let map: FreeMap = map(10, free);
            let found: Vec<u64> = map.blocks().into_iter().map(BlockId::index).collect();
            assert_eq!(
                (map.len(), found.as_slice()),
                (*len, *blocks),
                "free: {free:?}"
            );
        }
    }

    #[test]
    fn encode_then_decode() {
        let map: FreeMap = map(40, &[(2, 4), (9, 10), (20, 33)]);
        let bytes: Vec<u8> = map.encode();
        assert_eq!(bytes.len(), 8 + 8 + 3 * 16);
        assert_eq!(FreeMap::decode(&bytes), Some(map));
        let empty: FreeMap = FreeMap::new(2, BlockRuns::default());
        assert_eq!(FreeMap::decode(&empty.encode()), Some(empty));
    }

    /// Encodes a map with the `len` and the `runs`, which can be any numbers.
    fn encode(len: u64, runs: &[(u64, u64)]) -> Vec<u8> {
        let mut bytes: Vec<u8> = Vec::default();
        Encoding::put_number(&mut bytes, len);
        Encoding::put_number(&mut bytes, runs.len() as u64);
        for (start, end) in runs {
            Encoding::put_number(&mut bytes, *start);
            Encoding::put_number(&mut bytes, *end);
        }
        bytes
    }

    #[test]
    fn decode_cases() {
        let valid: Vec<u8> = encode(20, &[(2, 4), (5, 9)]);
        let test_cases: &[(&str, Vec<u8>, bool)] = &[
            ("valid", valid.clone(), true),
            ("short", valid[..valid.len() - 1].to_vec(), false),
            ("long", [valid.as_slice(), &[0]].concat(), false),
            ("a run in the header", encode(20, &[(1, 4)]), false),
            ("an empty run", encode(20, &[(4, 4)]), false),
            ("runs that touch", encode(20, &[(2, 4), (4, 9)]), false),
            ("runs out of order", encode(20, &[(5, 9), (2, 4)]), false),
            ("a run at the length", encode(20, &[(5, 20)]), false),
            ("a length past the last block", encode(u64::MAX, &[]), false),
            (
                "a count past the runs",
                encode(20, &[(2, 4)])[..16].to_vec(),
                false,
            ),
        ];
        for (name, bytes, whole) in test_cases {
            let decoded: Option<FreeMap> = FreeMap::decode(bytes);
            assert_eq!(decoded.is_some(), *whole, "case: {name}");
        }
    }

    #[test]
    fn read_a_written_map() {
        let file: MemoryFile = MemoryFile::new();
        let map: FreeMap = map(300, &[(2, 4), (9, 10)]);
        let blocks: Vec<BlockId> = BlockId::new(5).run(1);
        block_on(BlockChain::write(&file, &blocks, &map.encode())).unwrap();
        assert_eq!(block_on(FreeMap::read(&file, blocks[0])), Ok((map, blocks)));
        let broken: Vec<BlockId> = BlockId::new(6).run(1);
        block_on(BlockChain::write(&file, &broken, b"not a map")).unwrap();
        let read: Result<(FreeMap, Vec<BlockId>), Error> =
            block_on(FreeMap::read(&file, broken[0]));
        assert_eq!(read, Err(BlockChain::CORRUPT));
    }
}
