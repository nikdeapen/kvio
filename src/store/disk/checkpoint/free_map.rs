use crate::Error;
use crate::disk::{
    BlockChain, BlockChange, BlockFile, BlockId, BlockRuns, Encoding, MapParts, StoreHeader,
};
use std::collections::HashSet;
use std::ops::Range;

/// The free blocks of a store's file once a checkpoint is on disk.
///
/// # Note
/// - It's stored in parts, each in a block chain. The checkpoint's header names the last part.
/// - The first part is the base, which has every free run as of its checkpoint.
/// - A part after the base has the changes of the free blocks since the part before it.
/// - A checkpoint writes one part. So it writes as much as changed, and not the whole map.
/// - Its part is a new base once the parts after the base would be as long as the base.
/// - Each part has the file's length as well, and the blocks that its checkpoint frees.
/// - The blocks from the length on are free as well.
/// - A block of the log, or of the map itself, can be free in it. An open takes them back.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct FreeMap {
    /// The block after the last block in use, as of the last part.
    len: u64,

    /// The free blocks as of the last part. No run of theirs ends at the length.
    free: BlockRuns,

    /// The blocks that the checkpoint frees.
    freed: BlockRuns,

    parts: MapParts,
}

impl FreeMap {
    //! Constants

    /// The index that a base names as the first block of the part before it.
    const NO_PART: u64 = u64::MAX;

    /// The length of an encoded part before its changes.
    const HEADER_LEN: usize = 3 * size_of::<u64>();

    /// The length of an encoded freed run.
    const RUN_LEN: usize = 2 * size_of::<u64>();
}

impl FreeMap {
    //! Properties

    /// Gets where the map is.
    #[cfg(test)]
    pub(crate) fn parts(&self) -> &MapParts {
        &self.parts
    }

    /// Checks if a file can have the map.
    ///
    /// # Note
    /// - Its free blocks and its freed ones must be apart, between the header and the length.
    /// - No free run can end at the length.
    fn is_whole(&self) -> bool {
        let is_within = |runs: &BlockRuns, end: u64| {
            let first: Option<Range<u64>> = runs.runs().next();
            first.is_none_or(|first| first.start >= StoreHeader::END)
                && runs.last().is_none_or(|last| last.end <= end)
        };
        (StoreHeader::END..=BlockId::MAX_INDEX + 1).contains(&self.len)
            && is_within(&self.free, self.len.saturating_sub(1))
            && is_within(&self.freed, self.len)
            && self.freed.runs().all(|run| !self.free.is_overlapping(&run))
    }

    /// Asserts that each block from the header's end to the file's end is free or `held`, not both.
    ///
    /// # Note
    /// - The file is as an open finds it, so the map's own blocks are held as well.
    #[cfg(test)]
    pub(crate) fn assert_partition(&self, held: Vec<BlockId>) {
        use crate::disk::BlockAllocator;

        let allocator: BlockAllocator = BlockAllocator::from_map(self.clone(), Vec::default());
        let mut blocks: Vec<u64> = held.iter().map(|block| block.index()).collect();
        blocks.extend(self.parts.blocks().map(BlockId::index));
        let free = allocator.free().into_iter();
        blocks.extend(free.flat_map(|(start, end)| start..end));
        blocks.sort();
        let doubled = blocks.windows(2).filter(|pair| pair[0] == pair[1]);
        let doubled: Vec<u64> = doubled.map(|pair| pair[0]).collect();
        let range = StoreHeader::END..allocator.len();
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

    /// Converts the map into its length, its free blocks, its freed blocks and its parts.
    pub(crate) fn into_parts(self) -> (u64, BlockRuns, BlockRuns, MapParts) {
        (self.len, self.free, self.freed, self.parts)
    }
}

impl FreeMap {
    //! Read

    /// Reads the map whose last part starts at the `last` block of the `file`.
    ///
    /// # Errors
    /// - [Error::Corrupt] if a part isn't whole, or a file can't have the map.
    pub(crate) async fn read(file: &impl BlockFile, last: BlockId) -> Result<Self, Error> {
        let parts: Vec<(Vec<u8>, Vec<BlockId>)> = Self::read_parts(file, last).await?;
        let mut free: BlockRuns = BlockRuns::default();
        let (mut len, mut freed): (u64, BlockRuns) = (0, BlockRuns::default());
        for (bytes, _) in &parts {
            (len, freed) = Self::apply(bytes, &mut free).ok_or(Error::Corrupt)?;
        }
        let parts = parts.into_iter().map(|(_, blocks)| blocks);
        let map: Self = Self {
            len,
            free,
            freed,
            parts: MapParts::new(parts.collect()),
        };
        map.is_whole().then_some(map).ok_or(Error::Corrupt)
    }

    /// Reads the parts of the map from the base on, each as its bytes and its blocks.
    ///
    /// # Note
    /// - The last part starts at the `last` block of the `file`.
    ///
    /// # Errors
    /// - [Error::Corrupt] if a part isn't whole, or the parts loop.
    async fn read_parts(
        file: &impl BlockFile,
        last: BlockId,
    ) -> Result<Vec<(Vec<u8>, Vec<BlockId>)>, Error> {
        let mut parts: Vec<(Vec<u8>, Vec<BlockId>)> = Vec::default();
        let mut seen: HashSet<BlockId> = HashSet::default();
        let mut next: u64 = last.index();
        while next != Self::NO_PART {
            if !(StoreHeader::END..=BlockId::MAX_INDEX).contains(&next) {
                return Err(Error::Corrupt);
            }
            let first: BlockId = BlockId::new(next);
            if seen.contains(&first) {
                return Err(Error::Corrupt);
            }
            let part: (Vec<u8>, Vec<BlockId>) = BlockChain::read(file, first).await?;
            for block in &part.1 {
                if block.index() < StoreHeader::END || !seen.insert(*block) {
                    return Err(Error::Corrupt);
                }
            }
            next = Self::before(&part.0).ok_or(Error::Corrupt)?;
            parts.push(part);
        }
        parts.reverse();
        Ok(parts)
    }
}

impl FreeMap {
    //! Encoding

    /// Gets the length of an encoded part with a number of `changes` and of `freed` runs.
    pub(crate) fn encoded_len(changes: usize, freed: usize) -> usize {
        Self::HEADER_LEN + changes * BlockChange::ENCODED_LEN + freed * Self::RUN_LEN
    }

    /// Encodes the part after the one that starts at the `before` block.
    ///
    /// # Note
    /// - The part has the `len`, the `changes` since the part before it, and the `freed` blocks.
    /// - A base has no part before it. Its changes free each of its free runs.
    /// - It's the block of the part before it, the length, the number of changes, then each change.
    /// - Then it's each freed run, as its first block and the one after.
    pub(crate) fn encode(
        before: Option<BlockId>,
        len: u64,
        changes: impl ExactSizeIterator<Item = BlockChange>,
        freed: &BlockRuns,
    ) -> Vec<u8> {
        let capacity: usize = Self::encoded_len(changes.len(), freed.len());
        let mut bytes: Vec<u8> = Vec::with_capacity(capacity);
        Encoding::put_number(&mut bytes, before.map_or(Self::NO_PART, BlockId::index));
        Encoding::put_number(&mut bytes, len);
        Encoding::put_number(&mut bytes, changes.len() as u64);
        for change in changes {
            change.encode(&mut bytes);
        }
        for run in freed.runs() {
            Encoding::put_number(&mut bytes, run.start);
            Encoding::put_number(&mut bytes, run.end);
        }
        bytes
    }

    /// Gets the index of the first block of the part before the part in the `bytes`.
    ///
    /// # Note
    /// - It gives [FreeMap::NO_PART] for a base.
    /// - It gives `None` unless the bytes start with that, or with the index of a block.
    fn before(mut bytes: &[u8]) -> Option<u64> {
        let before: u64 = Encoding::take_number(&mut bytes)?;
        (before == Self::NO_PART || (StoreHeader::END..=BlockId::MAX_INDEX).contains(&before))
            .then_some(before)
    }

    /// Applies the changes of the part in the `bytes` to the `free` blocks.
    ///
    /// # Note
    /// - It gives the part's length and its freed blocks.
    /// - It gives `None` unless the bytes are a whole part, whose freed runs rise.
    fn apply(mut bytes: &[u8], free: &mut BlockRuns) -> Option<(u64, BlockRuns)> {
        let bytes: &mut &[u8] = &mut bytes;
        let _: u64 = Encoding::take_number(bytes)?;
        let len: u64 = Encoding::take_number(bytes)?;
        let count: u64 = Encoding::take_number(bytes)?;
        if count > (bytes.len() / BlockChange::ENCODED_LEN) as u64 {
            return None;
        }
        for _ in 0..count {
            let change: BlockChange = BlockChange::decode(bytes)?;
            let run: &Range<u64> = change.run();
            if run.start < StoreHeader::END || run.end > BlockId::MAX_INDEX + 1 {
                return None;
            }
            change.apply(free);
        }
        let mut freed: BlockRuns = BlockRuns::default();
        while !bytes.is_empty() {
            let run: Range<u64> = Encoding::take_number(bytes)?..Encoding::take_number(bytes)?;
            let low: u64 = freed.last().map_or(0, |last| last.end);
            if run.start < low || run.start >= run.end {
                return None;
            }
            freed.insert(run);
        }
        Some((len, freed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryFile;
    use crate::store::suite::block_on;

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    /// Makes the set of the `runs`.
    fn set(runs: &[Run]) -> BlockRuns {
        let mut set: BlockRuns = BlockRuns::default();
        for (start, end) in runs {
            set.insert(*start..*end);
        }
        set
    }

    /// Encodes a part after the `before` one with the `len`, the `changes` and the `freed` runs.
    ///
    /// # Note
    /// - A change is whether it frees, with its run. The numbers can be any.
    fn part(before: u64, len: u64, changes: &[(bool, Run)], freed: &[Run]) -> Vec<u8> {
        let mut bytes: Vec<u8> = Vec::default();
        for number in [before, len, changes.len() as u64] {
            Encoding::put_number(&mut bytes, number);
        }
        for (is_freed, (start, end)) in changes {
            bytes.push(u8::from(*is_freed));
            Encoding::put_number(&mut bytes, *start);
            Encoding::put_number(&mut bytes, *end);
        }
        for (start, end) in freed {
            Encoding::put_number(&mut bytes, *start);
            Encoding::put_number(&mut bytes, *end);
        }
        bytes
    }

    #[test]
    fn encode_then_apply() {
        let free: BlockRuns = set(&[(2, 4), (9, 10), (20, 33)]);
        let freed: BlockRuns = set(&[(5, 6), (35, 40)]);
        let changes = free.runs().map(BlockChange::Freed);
        let bytes: Vec<u8> = FreeMap::encode(None, 40, changes, &freed);
        assert_eq!(bytes.len(), FreeMap::encoded_len(3, 2));
        assert_eq!(bytes.len(), 3 * 8 + 3 * 17 + 2 * 16);
        assert_eq!(FreeMap::before(&bytes), Some(FreeMap::NO_PART));
        let mut applied: BlockRuns = BlockRuns::default();
        let end: Option<(u64, BlockRuns)> = FreeMap::apply(&bytes, &mut applied);
        assert_eq!((end, &applied), (Some((40, freed)), &free));
        let changes: [BlockChange; 2] = [BlockChange::Taken(3..10), BlockChange::Freed(5..7)];
        let none: BlockRuns = BlockRuns::default();
        let before: Option<BlockId> = Some(BlockId::new(6));
        let bytes: Vec<u8> = FreeMap::encode(before, 50, changes.into_iter(), &none);
        assert_eq!(FreeMap::before(&bytes), Some(6));
        let end: Option<(u64, BlockRuns)> = FreeMap::apply(&bytes, &mut applied);
        let expected: BlockRuns = set(&[(2, 3), (5, 7), (20, 33)]);
        assert_eq!((end, applied), (Some((50, none)), expected));
    }

    #[test]
    fn apply_cases() {
        let changes: [(bool, Run); 2] = [(true, (2, 4)), (false, (3, 9))];
        let valid: Vec<u8> = part(7, 20, &changes, &[(5, 6), (6, 9)]);
        let test_cases: &[(&str, Vec<u8>, bool)] = &[
            ("valid", valid.clone(), true),
            (
                "no changes or freed runs",
                part(u64::MAX, 2, &[], &[]),
                true,
            ),
            ("short", valid[..valid.len() - 1].to_vec(), false),
            ("long", [valid.as_slice(), &[0]].concat(), false),
            (
                "an empty change",
                part(7, 20, &[(true, (4, 4))], &[]),
                false,
            ),
            (
                "a count past the changes",
                valid[..3 * 8 + 17].to_vec(),
                false,
            ),
            ("an empty freed run", part(7, 20, &[], &[(4, 4)]), false),
            (
                "freed runs that fall",
                part(7, 20, &[], &[(5, 9), (2, 4)]),
                false,
            ),
            (
                "a block freed twice",
                part(7, 20, &[], &[(2, 5), (4, 9)]),
                false,
            ),
            (
                "a change in the header",
                part(7, 20, &[(true, (1, 3))], &[]),
                false,
            ),
            (
                "a change past the last block",
                part(7, 20, &[(true, (2, BlockId::MAX_INDEX + 2))], &[]),
                false,
            ),
        ];
        for (name, bytes, whole) in test_cases {
            let end: Option<(u64, BlockRuns)> = FreeMap::apply(bytes, &mut BlockRuns::default());
            assert_eq!(end.is_some(), *whole, "case: {name}");
        }
        let mut huge_count: Vec<u8> = Vec::default();
        for number in [FreeMap::NO_PART, 20, u64::MAX] {
            Encoding::put_number(&mut huge_count, number);
        }
        assert_eq!(FreeMap::apply(&huge_count, &mut BlockRuns::default()), None);
        let past: Vec<u8> = part(BlockId::MAX_INDEX + 1, 20, &[], &[]);
        assert_eq!(FreeMap::before(&past), None);
        assert_eq!(FreeMap::before(&part(0, 20, &[], &[])), None);
        assert_eq!(FreeMap::before(&part(1, 20, &[], &[])), None);
        assert_eq!(FreeMap::before(&[1, 2, 3]), None);
    }

    /// Writes the `bytes` of a part to a chain of the `file` that starts at the `first` block.
    fn write(file: &MemoryFile, first: u64, bytes: &[u8]) {
        let count: u64 = BlockChain::blocks_for(bytes.len()) as u64;
        let blocks: Vec<BlockId> = BlockId::new(first).run(count);
        block_on(BlockChain::write(file, &blocks, bytes)).unwrap();
    }

    #[test]
    fn read_the_parts_from_the_base_on() {
        let file: MemoryFile = MemoryFile::new();
        let free = (0..300).map(|run| (true, (10 + 2 * run, 11 + 2 * run)));
        let free: Vec<(bool, Run)> = free.collect();
        write(&file, 2, &part(u64::MAX, 700, &free, &[(650, 700)]));
        let changes: [(bool, Run); 2] = [(false, (10, 500)), (true, (20, 21))];
        write(&file, 5, &part(2, 800, &changes, &[]));
        let freed: [Run; 2] = [(7, 9), (890, 900)];
        write(&file, 4, &part(5, 900, &[(false, (600, 608))], &freed));
        let map: FreeMap = block_on(FreeMap::read(&file, BlockId::new(4))).unwrap();
        let parts = [(2, 2), (5, 1), (4, 1)].map(|(first, count)| BlockId::new(first).run(count));
        assert_eq!(map.parts, MapParts::new(parts.to_vec()));
        let mut expected: BlockRuns = set(&[(20, 21)]);
        for run in 245..300 {
            expected.insert(10 + 2 * run..11 + 2 * run);
        }
        expected.remove(600..608);
        let (len, free, freed, _): (u64, BlockRuns, BlockRuns, MapParts) = map.into_parts();
        assert_eq!((len, free), (900, expected));
        assert_eq!(freed, set(&[(7, 9), (890, 900)]));
        let base: FreeMap = block_on(FreeMap::read(&file, BlockId::new(2))).unwrap();
        assert_eq!(base.len, 700);
        assert_eq!(base.parts, MapParts::new(vec![BlockId::new(2).run(2)]));
        assert_eq!(base.freed, set(&[(650, 700)]));
    }

    #[test]
    fn read_a_broken_map() {
        let free: (bool, Run) = (true, (10, 15));
        let valid: Vec<u8> = part(2, 20, &[(true, (3, 5))], &[(8, 10), (19, 20)]);
        let test_cases: &[(&str, Vec<u8>, bool)] = &[
            ("valid", valid, true),
            ("bytes that are no part", b"not a part".to_vec(), false),
            (
                "a part before that is no part",
                part(6, 20, &[], &[]),
                false,
            ),
            (
                "a part before past the file",
                part(900, 20, &[], &[]),
                false,
            ),
            (
                "a part before past each block",
                part(u64::MAX - 1, 20, &[], &[]),
                false,
            ),
            ("parts that loop", part(4, 20, &[], &[]), false),
            ("a length in the header", part(u64::MAX, 0, &[], &[]), false),
            ("a length of one block", part(u64::MAX, 1, &[], &[]), false),
            (
                "a length past the last block",
                part(2, u64::MAX, &[], &[]),
                false,
            ),
            (
                "a free run in the header",
                part(2, 20, &[(true, (1, 3))], &[]),
                false,
            ),
            ("a free run at the length", part(2, 15, &[], &[]), false),
            ("a free run past the length", part(2, 12, &[], &[]), false),
            (
                "a freed run in the header",
                part(2, 20, &[], &[(0, 1)]),
                false,
            ),
            (
                "a freed run past the length",
                part(2, 20, &[], &[(19, 21)]),
                false,
            ),
            (
                "a freed run that is free",
                part(2, 20, &[], &[(14, 16)]),
                false,
            ),
        ];
        for (name, bytes, whole) in test_cases {
            let file: MemoryFile = MemoryFile::new();
            write(&file, 2, &part(u64::MAX, 20, &[free], &[]));
            write(&file, 6, b"not a part");
            write(&file, 4, bytes);
            let read: Result<FreeMap, Error> = block_on(FreeMap::read(&file, BlockId::new(4)));
            assert_eq!(read.is_ok(), *whole, "case: {name}");
            assert!(read.is_ok() || read == Err(Error::Corrupt), "case: {name}");
        }
        // Two parts sharing a non-head chain block must be rejected.
        let file: MemoryFile = MemoryFile::new();
        let big: Vec<(bool, Run)> = (0..300)
            .map(|run| (true, (10 + 2 * run, 11 + 2 * run)))
            .collect();
        let base_bytes: Vec<u8> = part(u64::MAX, 700, &big, &[]);
        assert_eq!(BlockChain::blocks_for(base_bytes.len()), 2);
        block_on(BlockChain::write(
            &file,
            &[BlockId::new(2), BlockId::new(3)],
            &base_bytes,
        ))
        .unwrap();
        let delta_bytes: Vec<u8> = part(2, 700, &big, &[]);
        block_on(BlockChain::write(
            &file,
            &[BlockId::new(4), BlockId::new(3)],
            &delta_bytes,
        ))
        .unwrap();
        assert_eq!(
            block_on(FreeMap::read(&file, BlockId::new(4))),
            Err(Error::Corrupt)
        );
        // A chain block in the header area must be rejected.
        let file: MemoryFile = MemoryFile::new();
        block_on(BlockChain::write(
            &file,
            &[BlockId::new(2), BlockId::new(1)],
            &base_bytes,
        ))
        .unwrap();
        assert_eq!(
            block_on(FreeMap::read(&file, BlockId::new(2))),
            Err(Error::Corrupt)
        );
    }
}
