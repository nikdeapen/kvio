use crate::Error;
use crate::disk::{
    BlockChain, BlockChange, BlockId, BlockRuns, FreeMap, MapBase, MapImage, MapParts, MapStart,
};
use std::mem;
use std::ops::Range;

/// The allocator of the blocks of a store's file.
///
/// # Note
/// - It gives the lowest free blocks first, so the file stays as short as it can.
/// - The file grows when no free blocks fit.
/// - No free block is right before the length. Freeing the blocks there shortens it instead.
/// - It keeps the changes of its free blocks since the saved map, for the map's next part.
/// - A new base of the map has the free blocks while it's encoded. Meanwhile the file grows.
#[derive(Debug)]
pub(crate) struct BlockAllocator {
    /// The block after the last block in use.
    len: u64,

    /// The free blocks, all before the length.
    free: BlockRuns,

    /// The changes of the free blocks since the last map image was made, in order.
    changes: Vec<BlockChange>,

    /// The changes from when the saved map was made until the last image was, in order.
    unsaved: Vec<BlockChange>,

    /// Where the saved map is. Its blocks are in use.
    map: MapParts,

    /// Where the map of the last image is, with the blocks that it frees, until it's saved.
    next: Option<(MapParts, Vec<BlockId>)>,

    /// The runs freed while a new base of the map has the free blocks, if it has them.
    frozen: Option<Vec<Range<u64>>>,
}

impl BlockAllocator {
    //! Construction

    /// Creates the [BlockAllocator] for a file whose blocks before the `len` are all in use.
    ///
    /// # Note
    /// - The file has no saved map.
    pub(crate) fn new(len: u64) -> Self {
        Self {
            len,
            free: BlockRuns::default(),
            changes: Vec::default(),
            unsaved: Vec::default(),
            map: MapParts::default(),
            next: None,
            frozen: None,
        }
    }

    /// Creates the [BlockAllocator] for a file whose free blocks are the `map`'s, but the `held`.
    ///
    /// # Note
    /// - The map is the saved one. Its own blocks are held as well.
    /// - A held run can end past the map's length. Then the file grows to the run's end.
    /// - The blocks between the map's length and a held run past it are free.
    pub(crate) fn from_map(map: FreeMap, held: impl IntoIterator<Item = Range<u64>>) -> Self {
        let (len, free, freed, map): (u64, BlockRuns, BlockRuns, MapParts) = map.into_parts();
        let own: Vec<BlockId> = map.blocks().collect();
        let mut allocator: Self = Self {
            free,
            map,
            ..Self::new(len)
        };
        for run in freed.runs() {
            allocator.free_run(run);
        }
        let own = own.iter().map(|block| block.index()..block.index() + 1);
        for run in own.chain(held) {
            allocator.hold(run);
        }
        allocator
    }

    /// Takes the blocks of the `run` out of the free ones, and grows the file to hold them.
    fn hold(&mut self, run: Range<u64>) {
        if run.end > self.len {
            self.record(BlockChange::Freed(self.len..run.end));
            self.free.insert(self.len..run.end);
            self.len = run.end;
        }
        self.record(BlockChange::Taken(run.clone()));
        self.free.remove(run);
    }
}

impl BlockAllocator {
    //! Properties

    /// Gets the block after the last block in use.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Gets the total number of free blocks available for reuse.
    pub(crate) fn free_blocks(&self) -> u64 {
        let frozen: u64 = self
            .frozen
            .as_ref()
            .map_or(0, |runs| runs.iter().map(|run| run.end - run.start).sum());
        self.free.blocks() + frozen
    }

    /// Gets the free runs, each as its first block and the block after it.
    #[cfg(test)]
    pub(crate) fn free(&self) -> Vec<(u64, u64)> {
        self.free.runs().map(|run| (run.start, run.end)).collect()
    }

    /// Gets where the saved map is.
    #[cfg(test)]
    pub(crate) fn map(&self) -> &MapParts {
        &self.map
    }

    /// Checks whether a free run of `count` blocks exists before the `block`.
    pub(crate) fn has_free_run_before(&mut self, count: u64, block: BlockId) -> bool {
        self.free
            .find_run(count)
            .is_some_and(|start| start < block.index())
    }

    /// Checks whether any block in `run` is out of bounds or already free.
    pub(crate) fn is_free_or_past(&self, run: &Range<u64>) -> bool {
        run.start >= run.end || run.end > self.len || self.free.is_overlapping(run)
    }

    /// Gets the lowest free block index, if any block is free.
    pub(crate) fn lowest_free(&self) -> Option<u64> {
        self.free.runs().next().map(|run| run.start)
    }

    /// Gets the highest block index held by the saved free map.
    pub(crate) fn map_max_block(&self) -> Option<u64> {
        self.map.blocks().map(BlockId::index).max()
    }
}

impl BlockAllocator {
    //! Allocate

    /// Allocates `count` blocks in a row, and gives the first one.
    ///
    /// # Note
    /// - They come from the lowest free run that has them. With no such run the file grows.
    /// - The file grows as well while a new base of the map has the free blocks.
    ///
    /// # Panics
    /// - If the file can't grow.
    pub(crate) fn alloc_run(&mut self, count: u64) -> BlockId {
        if self.frozen.is_some() {
            return BlockId::new(self.grow(count));
        }
        match self.free.take_run(count) {
            Some(first) => {
                self.record(BlockChange::Taken(first..first + count));
                BlockId::new(first)
            }
            None => BlockId::new(self.grow(count)),
        }
    }

    /// Grows the file by `count` blocks, and gives the first one.
    ///
    /// # Panics
    /// - If the file can't grow.
    fn grow(&mut self, count: u64) -> u64 {
        let first: u64 = self.len;
        self.len += count;
        debug_assert!(self.len <= BlockId::MAX_INDEX + 1);

        first
    }

    /// Frees the blocks of the `run`.
    ///
    /// # Note
    /// - While a new base of the map has the free blocks, they're freed once it ends.
    ///
    /// # Panics
    /// - If one of the blocks isn't in use.
    pub(crate) fn free_run(&mut self, run: Range<u64>) {
        if let Some(frozen) = &mut self.frozen {
            frozen.push(run);
            return;
        }
        debug_assert!(run.end <= self.len && !self.free.is_overlapping(&run));

        self.record(BlockChange::Freed(run.clone()));
        self.free.insert(run);
        if let Some(last) = self.free.last()
            && last.end == self.len
        {
            self.record(BlockChange::Taken(last.clone()));
            self.free.remove(last.clone());
            self.len = last.start;
        }
    }

    /// Adds the `change` of the free blocks to the changes since the last map image was made.
    ///
    /// # Note
    /// - It's joined to the last change if the two are one change of a run.
    fn record(&mut self, change: BlockChange) {
        let last: Option<&mut BlockChange> = self.changes.last_mut();
        if !last.is_some_and(|last| last.join(&change)) {
            self.changes.push(change);
        }
    }
}

impl BlockAllocator {
    //! Map

    /// Makes the image of the map of the blocks that are free once the `freed` runs are.
    ///
    /// # Note
    /// - It's the next part of the saved map, with the changes of the free blocks since that map.
    /// - It's a new base if the saved map is due for one. See [MapParts::is_due].
    /// - Its blocks are free blocks, taken one at a time.
    /// - Save it once its checkpoint is on disk. See [BlockAllocator::save_map].
    ///
    /// # Errors
    /// - [Error::Corrupt] if a freed run is invalid, already free, duplicated, or in the map.
    pub(crate) fn try_map_image(
        &mut self,
        freed: impl IntoIterator<Item = Range<u64>>,
    ) -> Result<MapImage, Error> {
        match self.try_start_map(freed)? {
            MapStart::Part(image) => Ok(image),
            MapStart::Base(mut base) => {
                base.encode();
                Ok(self.end_base(base))
            }
        }
    }

    /// Makes the image of the map as [BlockAllocator::try_map_image] does, panicking on corruption.
    #[cfg(test)]
    pub(crate) fn map_image(&mut self, freed: impl IntoIterator<Item = Range<u64>>) -> MapImage {
        self.try_map_image(freed)
            .expect("freed runs must be valid and in use")
    }

    /// Starts the image of the map as [BlockAllocator::try_map_image] makes it.
    ///
    /// # Note
    /// - It gives the image of a part, or a new base to encode, then to end.
    /// - The base has the free blocks until it ends. See [BlockAllocator::end_base].
    ///
    /// # Errors
    /// - [Error::Corrupt] if a freed run is invalid, already free, duplicated, or in the map.
    pub(crate) fn try_start_map(
        &mut self,
        freed: impl IntoIterator<Item = Range<u64>>,
    ) -> Result<MapStart, Error> {
        self.try_start_map_with(freed, false)
    }

    /// Starts a map image, forcing a fresh base when `force_base` is true.
    ///
    /// # Errors
    /// - [Error::Corrupt] if a freed run is invalid, already free, duplicated, or in the map.
    pub(crate) fn try_start_map_with(
        &mut self,
        freed: impl IntoIterator<Item = Range<u64>>,
        force_base: bool,
    ) -> Result<MapStart, Error> {
        let mut runs: BlockRuns = BlockRuns::default();
        for run in freed {
            if self.is_free_or_past(&run) || runs.is_overlapping(&run) {
                return Err(Error::Corrupt);
            }
            runs.insert(run);
        }
        for block in self.map.blocks() {
            let run: Range<u64> = block.index()..block.index() + 1;
            if runs.is_overlapping(&run) {
                return Err(Error::Corrupt);
            }
        }
        self.unsaved.append(&mut self.changes);
        let len: usize = FreeMap::encoded_len(self.unsaved.len(), runs.len());
        match force_base || self.map.is_due(BlockChain::blocks_for(len)) {
            true => Ok(MapStart::Base(self.start_base(runs))),
            false => Ok(MapStart::Part(self.part_image(runs))),
        }
    }

    /// Starts the image of the map as [BlockAllocator::try_start_map] does, panicking on corruption.
    #[cfg(test)]
    pub(crate) fn start_map(&mut self, freed: impl IntoIterator<Item = Range<u64>>) -> MapStart {
        self.try_start_map(freed)
            .expect("freed runs must be valid and in use")
    }

    /// Starts a new base of the map, which frees the `freed` blocks.
    ///
    /// # Note
    /// - It frees the blocks of the saved map as well.
    /// - It has the free blocks as they are now. The blocks taken until it ends are past its length.
    fn start_base(&mut self, mut freed: BlockRuns) -> MapBase {
        let old: Vec<BlockId> = self.map.blocks().collect();
        for block in &old {
            freed.insert(block.index()..block.index() + 1);
        }
        self.frozen = Some(Vec::default());
        MapBase::new(self.len, mem::take(&mut self.free), freed, old)
    }

    /// Ends the new `base` of the map, once it's encoded, and gives its image.
    ///
    /// # Note
    /// - The free blocks come back from the base. Then the runs freed meanwhile are freed.
    ///
    /// # Panics
    /// - If no base was started.
    pub(crate) fn end_base(&mut self, base: MapBase) -> MapImage {
        debug_assert!(self.frozen.is_some());

        let (free, bytes, old): (BlockRuns, Vec<u8>, Vec<BlockId>) = base.into_parts();
        self.free = free;
        for run in self.frozen.take().unwrap_or_default() {
            self.free_run(run);
        }
        let parts: MapParts = MapParts::new(vec![self.alloc_chain(bytes.len())]);
        self.next = Some((parts.clone(), old));
        MapImage::new(parts, bytes)
    }

    /// Makes the image of a part after the saved map, which frees the `freed` blocks.
    fn part_image(&mut self, freed: BlockRuns) -> MapImage {
        let changes = self.unsaved.iter().cloned();
        let bytes: Vec<u8> = FreeMap::encode(self.map.last(), self.len, changes, &freed);
        let blocks: Vec<BlockId> = self.alloc_chain(bytes.len());
        let parts: MapParts = self.map.with_part(blocks);
        self.next = Some((parts.clone(), Vec::default()));
        MapImage::new(parts, bytes)
    }

    /// Allocates the blocks of a chain of `len` bytes, one at a time.
    fn alloc_chain(&mut self, len: usize) -> Vec<BlockId> {
        let count: usize = BlockChain::blocks_for(len);
        (0..count).map(|_| self.alloc_run(1)).collect()
    }

    /// Saves the map of the last image made, once its checkpoint is on disk.
    ///
    /// # Note
    /// - If the image is of a new base, it frees the blocks of the map that was saved before.
    /// - It does nothing if no image was made since the last one was saved.
    pub(crate) fn save_map(&mut self) {
        if let Some((map, freed)) = self.next.take() {
            self.map = map;
            self.unsaved = Vec::default();
            for block in freed {
                self.free_run(block.index()..block.index() + 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::MemoryFile;
    use crate::store::suite::{Random, block_on};

    /// A run, as its first block and the block after it.
    type Run = (u64, u64);

    #[test]
    fn alloc_run_grows_the_file() {
        let mut allocator: BlockAllocator = BlockAllocator::new(2);
        assert_eq!(allocator.alloc_run(3), BlockId::new(2));
        assert_eq!(allocator.alloc_run(4), BlockId::new(5));
        assert_eq!(allocator.len(), 9);
    }

    #[test]
    fn alloc_run_takes_the_lowest_that_fits() {
        let mut allocator: BlockAllocator = BlockAllocator::new(20);
        allocator.free_run(2..4);
        allocator.free_run(6..9);
        allocator.free_run(12..16);
        assert_eq!(allocator.alloc_run(3), BlockId::new(6));
        assert_eq!(allocator.alloc_run(3), BlockId::new(12));
        assert_eq!(allocator.alloc_run(3), BlockId::new(20));
        assert_eq!(allocator.free(), [(2, 4), (15, 16)]);
    }

    #[test]
    fn free_at_the_end_shortens_the_file() {
        let mut allocator: BlockAllocator = BlockAllocator::new(10);
        allocator.free_run(5..7);
        assert_eq!((allocator.len(), allocator.free()), (10, vec![(5, 7)]));
        allocator.free_run(7..10);
        assert_eq!((allocator.len(), allocator.free()), (5, vec![]));
    }

    #[test]
    fn changes_are_kept_in_order() {
        let (taken, freed) = (BlockChange::Taken, BlockChange::Freed);
        let mut allocator: BlockAllocator = BlockAllocator::new(20);
        allocator.free_run(4..9);
        allocator.free_run(15..17);
        for _ in 0..3 {
            let _: BlockId = allocator.alloc_run(1);
        }
        allocator.free_run(17..20);
        allocator.hold(22..23);
        let expected: [BlockChange; 7] = [
            freed(4..9),
            freed(15..17),
            taken(4..7),
            freed(17..20),
            taken(15..20),
            freed(15..23),
            taken(22..23),
        ];
        assert_eq!(allocator.changes, expected);
        assert_eq!(
            (allocator.len(), allocator.free()),
            (23, vec![(7, 9), (15, 22)])
        );
        let mut free: BlockRuns = BlockRuns::default();
        for change in &allocator.changes {
            change.apply(&mut free);
        }
        assert_eq!(free, allocator.free);
    }

    /// Makes the set of the `runs`.
    fn set(runs: &[Run]) -> BlockRuns {
        let mut set: BlockRuns = BlockRuns::default();
        for (start, end) in runs {
            set.insert(*start..*end);
        }
        set
    }

    /// Makes an allocator of a file with the `len`, where each block that is `free` is.
    fn allocator_of(len: u64, free: impl Fn(u64) -> bool) -> BlockAllocator {
        let mut allocator: BlockAllocator = BlockAllocator::new(len);
        for block in (2..len).filter(|block| free(*block)) {
            allocator.free_run(block..block + 1);
        }
        allocator
    }

    /// Writes the `image` to the `file`, and opens an allocator from the map that reads back.
    fn open(image: &MapImage, file: &MemoryFile) -> BlockAllocator {
        block_on(image.write(file)).unwrap();
        let map: FreeMap = block_on(FreeMap::read(file, image.first())).unwrap();
        BlockAllocator::from_map(map, Vec::default())
    }

    /// Gets the length and the free runs that an open of the `map` finds.
    ///
    /// # Note
    /// - The map is of a file with the `len` and the `free` runs, once the `freed` runs are.
    /// - Its own blocks are held. The blocks of the `saved` map that it doesn't keep are free.
    fn opened(
        (len, free): (u64, &[Run]),
        freed: &[Range<u64>],
        saved: &MapParts,
        map: &MapParts,
    ) -> (u64, Vec<Run>) {
        let mut allocator: BlockAllocator = BlockAllocator::new(len);
        allocator.free = set(free);
        for run in freed {
            allocator.free_run(run.clone());
        }
        let kept = |block: &BlockId| map.blocks().any(|kept| kept == *block);
        for block in saved.blocks().filter(|block| !kept(block)) {
            allocator.free_run(block.index()..block.index() + 1);
        }
        for block in map.blocks() {
            allocator.hold(block.index()..block.index() + 1);
        }
        (allocator.len(), allocator.free())
    }

    #[test]
    fn map_image_of_a_base() {
        let mut allocator: BlockAllocator = allocator_of(2000, |block| block % 3 == 0);
        let free: Vec<Run> = allocator.free();
        let freed: [Range<u64>; 2] = [4..6, 1999..2000];
        let image: MapImage = allocator.map_image(freed.clone());
        assert_eq!(image.blocks(), [3, 6, 9].map(BlockId::new));
        assert_eq!(image.parts(), &MapParts::new(vec![image.blocks().to_vec()]));
        assert_eq!(allocator.free(), free[3..]);
        assert_eq!(allocator.map(), &MapParts::default());
        let file: MemoryFile = MemoryFile::new();
        let found: BlockAllocator = open(&image, &file);
        let saved: MapParts = MapParts::default();
        let expected: (u64, Vec<Run>) = opened((2000, &free), &freed, &saved, image.parts());
        assert_eq!((found.len(), found.free()), expected);
        assert_eq!(found.len(), 1998);
        allocator.save_map();
        assert_eq!(allocator.map(), image.parts());
    }

    #[test]
    fn a_base_is_of_the_free_blocks_as_they_were_when_it_started() {
        let mut allocator: BlockAllocator = allocator_of(2000, |block| block % 3 == 0);
        let free: Vec<Run> = allocator.free();
        let freed: [Range<u64>; 2] = [4..6, 1999..2000];
        let MapStart::Base(mut base) = allocator.start_map(freed.clone()) else {
            panic!("the map isn't due for a base");
        };
        assert_eq!(allocator.alloc_run(2), BlockId::new(2000));
        allocator.free_run(7..8);
        assert_eq!((allocator.len(), allocator.free()), (2002, vec![]));
        base.encode();
        let image: MapImage = allocator.end_base(base);
        assert_eq!(image.blocks(), [3, 6, 7].map(BlockId::new));
        assert_eq!(
            (allocator.len(), allocator.free()),
            (2002, free[2..].to_vec())
        );
        let found: BlockAllocator = open(&image, &MemoryFile::new());
        let saved: MapParts = MapParts::default();
        let expected: (u64, Vec<Run>) = opened((2000, &free), &freed, &saved, image.parts());
        assert_eq!((found.len(), found.free()), expected);
    }

    #[test]
    fn map_image_of_the_changes_until_a_base_is_due() {
        let file: MemoryFile = MemoryFile::new();
        let mut allocator: BlockAllocator = allocator_of(2000, |block| block % 3 == 0);
        let base: MapImage = allocator.map_image([]);
        block_on(base.write(&file)).unwrap();
        allocator.save_map();
        let mut parts: Vec<Vec<BlockId>> = vec![base.blocks().to_vec()];
        for round in 0..2 {
            allocator.free_run(1000 + round..1001 + round);
            let freed: [Range<u64>; 2] = [499 + 3 * round..501 + 3 * round, 1999..2000];
            let (len, free): (u64, Vec<Run>) = (allocator.len(), allocator.free());
            let image: MapImage = allocator.map_image(freed.clone());
            parts.push(image.blocks().to_vec());
            assert_eq!(image.blocks().len(), 1, "round: {round}");
            assert_eq!(
                image.parts(),
                &MapParts::new(parts.clone()),
                "round: {round}"
            );
            let found: BlockAllocator = open(&image, &file);
            let saved: MapParts = allocator.map().clone();
            let expected: (u64, Vec<Run>) = opened((len, &free), &freed, &saved, image.parts());
            assert_eq!((found.len(), found.free()), expected, "round: {round}");
            allocator.save_map();
        }
        let image: MapImage = allocator.map_image([]);
        assert_eq!(image.parts(), &MapParts::new(vec![image.blocks().to_vec()]));
        assert_eq!(image.blocks().len(), 3);
        let found: BlockAllocator = open(&image, &file);
        allocator.save_map();
        assert_eq!(
            (found.len(), found.free()),
            (allocator.len(), allocator.free())
        );
        for block in parts.concat() {
            let run: Range<u64> = block.index()..block.index() + 1;
            assert!(allocator.free.is_overlapping(&run), "block: {block:?}");
        }
    }

    #[test]
    fn an_unsaved_map_image_leaves_the_saved_map() {
        let file: MemoryFile = MemoryFile::new();
        let mut allocator: BlockAllocator = allocator_of(8000, |block| block % 3 == 0);
        let saved: MapImage = allocator.map_image([]);
        block_on(saved.write(&file)).unwrap();
        allocator.save_map();
        allocator.free_run(4000..4001);
        let dropped: MapImage = allocator.map_image([]);
        assert_eq!(allocator.map(), saved.parts());
        allocator.free_run(7000..7001);
        let retired = dropped.blocks().iter();
        let retired: Vec<Range<u64>> = retired
            .map(|block| block.index()..block.index() + 1)
            .collect();
        let free: Vec<Run> = allocator.free();
        let next: MapImage = allocator.map_image(retired.iter().cloned());
        assert_eq!(
            next.parts(),
            &saved.parts().with_part(next.blocks().to_vec())
        );
        let found: BlockAllocator = open(&next, &file);
        let expected: (u64, Vec<Run>) =
            opened((8000, &free), &retired, saved.parts(), next.parts());
        assert_eq!((found.len(), found.free()), expected);
        assert!(
            found.free.is_overlapping(&(4000..4001)) && found.free.is_overlapping(&(7000..7001))
        );
    }

    /// Takes or frees blocks of the `allocator` at random, and keeps track of the `used` ones.
    fn change(allocator: &mut BlockAllocator, used: &mut Vec<u64>, random: &mut Random) {
        for _ in 0..random.next_below(12) {
            if random.next_below(3) == 0 || used.is_empty() {
                let count: u64 = 1 + random.next_below(3) as u64;
                let first: u64 = allocator.alloc_run(count).index();
                used.extend(first..first + count);
            } else {
                let block: u64 = used.swap_remove(random.next_below(used.len()));
                allocator.free_run(block..block + 1);
            }
        }
    }

    /// Takes up to `most` of the `used` blocks at random, for a checkpoint to free.
    fn take_used(used: &mut Vec<u64>, random: &mut Random, most: usize) -> Vec<Range<u64>> {
        let count: usize = random.next_below(most + 1).min(used.len());
        let blocks = (0..count).map(|_| used.swap_remove(random.next_below(used.len())));
        blocks.map(|block| block..block + 1).collect()
    }

    #[test]
    fn random_maps_read_back() {
        let mut random: Random = Random::new(41);
        let file: MemoryFile = MemoryFile::new();
        let mut allocator: BlockAllocator = allocator_of(6000, |block| block % 2 == 0);
        let mut used: Vec<u64> = (2..6000).filter(|block| block % 2 == 1).collect();
        let mut retired: Vec<Range<u64>> = Vec::default();
        let mut bases: usize = 0;
        for round in 0..300 {
            change(&mut allocator, &mut used, &mut random);
            let mut freed: Vec<Range<u64>> = take_used(&mut used, &mut random, 6);
            freed.append(&mut retired);
            let (len, free): (u64, Vec<Run>) = (allocator.len(), allocator.free());
            let saved: MapParts = allocator.map().clone();
            let image: MapImage = allocator.map_image(freed.iter().cloned());
            let found: BlockAllocator = open(&image, &file);
            let expected: (u64, Vec<Run>) = opened((len, &free), &freed, &saved, image.parts());
            assert_eq!((found.len(), found.free()), expected, "round: {round}");
            if random.next_below(4) == 0 {
                retired = freed;
                let blocks = image.blocks().iter();
                retired.extend(blocks.map(|block| block.index()..block.index() + 1));
                continue;
            }
            for run in freed {
                allocator.free_run(run);
            }
            allocator.save_map();
            let saved: (u64, Vec<Run>) = (allocator.len(), allocator.free());
            assert_eq!((found.len(), found.free()), saved, "round: {round}");
            assert_eq!(found.map(), allocator.map(), "round: {round}");
            bases +=
                usize::from(image.blocks() == allocator.map().blocks().collect::<Vec<BlockId>>());
            if random.next_below(5) == 0 {
                allocator = found;
            }
        }
        assert!((5..100).contains(&bases), "bases: {bases}");
    }

    #[test]
    fn from_map() {
        let test_cases: &[(&[Run], u64, &[Run])] = &[
            (&[], 12, &[(3, 4), (5, 9)]),
            (&[(5, 6)], 12, &[(3, 4), (6, 9)]),
            (&[(6, 7), (3, 4)], 12, &[(5, 6), (7, 9)]),
            (&[(14, 15)], 15, &[(3, 4), (5, 9), (12, 14)]),
            (&[(12, 15), (20, 21)], 21, &[(3, 4), (5, 9), (15, 20)]),
        ];
        for (held, len, free) in test_cases {
            let file: MemoryFile = MemoryFile::new();
            let mut allocator: BlockAllocator = BlockAllocator::new(12);
            allocator.free_run(2..4);
            allocator.free_run(5..9);
            let image: MapImage = allocator.map_image([]);
            block_on(image.write(&file)).unwrap();
            let map: FreeMap = block_on(FreeMap::read(&file, image.first())).unwrap();
            let runs = held.iter().map(|(start, end)| *start..*end);
            let allocator: BlockAllocator = BlockAllocator::from_map(map, runs);
            let expected: (u64, Vec<Run>) = (*len, free.to_vec());
            assert_eq!(
                (allocator.len(), allocator.free()),
                expected,
                "held: {held:?}"
            );
        }
    }

    #[test]
    fn try_start_map_rejects_inconsistent_runs() {
        let mut allocator: BlockAllocator = BlockAllocator::new(20);
        allocator.free_run(5..7);
        let base: MapImage = allocator.map_image([]);
        let map_block: u64 = base.blocks()[0].index();
        allocator.save_map();
        let cases: &[(&str, &[Run])] = &[
            ("empty run", &[(8, 8)]),
            ("reversed run", &[(9, 8)]),
            ("past length", &[(19, 21)]),
            ("already free", &[(6, 8)]),
            ("duplicate freed", &[(10, 12), (11, 13)]),
            ("overlaps saved map", &[(map_block, map_block + 1)]),
        ];
        for (name, runs) in cases {
            let iter = runs.iter().map(|(start, end)| *start..*end);
            assert_eq!(
                allocator.try_start_map(iter).err(),
                Some(Error::Corrupt),
                "case: {name}"
            );
        }
        assert!(allocator.try_start_map(std::iter::once(10..12)).is_ok());
    }
}
