use crate::disk::{
    BlockChain, BlockFile, BlockId, BlockRuns, EarlyPlan, ImagePlan, ImageSave, InnerPage,
    LeafEntry, LeafPage, LoadedPage, MissingPage, Page, PageId, PageImage, PageTable, PlanNode,
    StoreFile, StoreHeader, TreeImage, TreeRange, ValueImage, ValueRun,
};
use crate::{Bounds, Direction, Error, Index, IndexEntry, KeyRange, KeyValue, KeyWrites};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashSet};
use std::mem;
use std::ops::{Bound, Range};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

/// Cache-line-padded pin delta for the tree's current version.
#[repr(align(128))]
#[derive(Debug, Default)]
struct PinShard(AtomicIsize);

/// Tracks pinned versions with lock-free sharded counters for the current version.
#[derive(Debug)]
struct PinTable {
    current: Box<[PinShard]>,
    old: Mutex<BTreeMap<u64, usize>>,
}

impl PinTable {
    /// Creates a pin table sized to the host core count.
    fn new() -> Self {
        let count: usize = std::thread::available_parallelism()
            .map_or(8, |n| n.get().next_power_of_two())
            .clamp(8, 64);
        let current: Box<[PinShard]> = (0..count).map(|_| PinShard::default()).collect();
        Self {
            current,
            old: Mutex::default(),
        }
    }

    /// Gets the calling thread's shard index.
    fn shard(&self) -> usize {
        static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed);
        }
        SHARD.with(|index| *index) & (self.current.len() - 1)
    }

    /// Increments the pin count for the current version without locking.
    fn pin_current(&self) {
        self.current[self.shard()].0.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrements the pin count for the current version without locking.
    fn unpin_current(&self) {
        self.current[self.shard()].0.fetch_sub(1, Ordering::Relaxed);
    }

    /// Drains current-version shard deltas under exclusive tree access.
    fn drain_current(&mut self) -> usize {
        let mut total: isize = 0;
        for shard in &mut self.current {
            total += *shard.0.get_mut();
            *shard.0.get_mut() = 0;
        }
        debug_assert!(total >= 0);
        total as usize
    }

    /// Checks whether any version is currently pinned.
    #[cfg(test)]
    fn is_pinned(&self) -> bool {
        let current: isize = self
            .current
            .iter()
            .map(|shard| shard.0.load(Ordering::Relaxed))
            .sum();
        current > 0 || !self.old.lock().expect("tree pins lock poisoned").is_empty()
    }
}

impl Default for PinTable {
    fn default() -> Self {
        Self::new()
    }
}

/// A B+tree of the committed entries of a store.
///
/// # Note
/// - Its leaves hold the entries in key order. Its inner pages lead each key to one leaf.
/// - Every leaf is at the same depth.
/// - A page that grows too large for a block splits into pages of about the same length.
/// - A leaf splits at a key that was written in key order, so keys written in order fill it.
/// - So does a leaf with a key written in reverse key order, so those keys fill it as well.
/// - A page that shrinks to a quarter of a block merges with a sibling, if the two fit in one.
/// - It keeps the old values that a read as of a pinned version can see.
/// - Once the last pin of a version is gone, the next commit drops the values only it could see.
/// - A checkpoint writes the pages that changed since the last one. See [Tree::image].
/// - A large value has a run of blocks of its own, which later checkpoints reuse.
/// - Once a checkpoint writes a large value, a read reads it from the file. See [Index::pin].
/// - A tree read from a file reads each page the first time a read or commit needs it.
/// - A page that shrinks merges only with a sibling that was read.
/// - Else it waits for the next commit, which reads the sibling first, then merges the two.
/// - Pages are dropped from memory past the bytes it keeps. See [Tree::set_cache_bytes].
#[derive(Debug)]
pub(crate) struct Tree {
    version: u64,
    root: PageId,
    pages: PageTable,

    /// The number of pins of each pinned version.
    pins: PinTable,

    /// The keys with old values kept for pins, each with the version at which one can drop.
    stale: BinaryHeap<Reverse<(u64, Vec<u8>)>>,

    /// The keys queued in `stale`.
    stale_keys: HashSet<Vec<u8>>,

    /// The pages that wait to merge with a sibling that is yet to be read.
    ///
    /// # Note
    /// - Each is a key and a level. It's the page at the level on the way down to the key.
    shrunk: Vec<(Vec<u8>, u8)>,

    /// The number of bytes that the pages in memory can count for.
    cache_bytes: usize,

    /// Whether the images compress the large values. See [ValueRun::bytes_of].
    compress_values: bool,
}

/// A step down a [Tree], as an inner page and the index of the child it goes to.
#[derive(Copy, Clone, Debug)]
struct Step {
    page: PageId,
    index: usize,
}

/// A page read from a file, with the first block of each of its children, and its own blocks.
pub(crate) type ReadPage = (Page, Vec<BlockId>, Vec<BlockId>);

impl Tree {
    //! Construction

    /// Creates the [Tree] with the `values`, as of the commit with the `version`.
    ///
    /// # Note
    /// - Each value has the `version`.
    pub(crate) fn new(version: u64, values: BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        let mut tree: Self = Self::without_pages(version);
        tree.root = tree.pages.add(Page::Leaf(LeafPage::default()));
        for (key, value) in values {
            tree.write(&key, Some(value), version);
        }
        tree
    }

    /// Creates the [Tree] with no pages, as of the commit with the `version`.
    ///
    /// # Note
    /// - Its root is yet to be added.
    fn without_pages(version: u64) -> Self {
        Self {
            version,
            root: PageId::new(0),
            pages: PageTable::default(),
            pins: PinTable::default(),
            stale: BinaryHeap::default(),
            stale_keys: HashSet::default(),
            shrunk: Vec::default(),
            cache_bytes: usize::MAX,
            compress_values: false,
        }
    }
}

impl Default for Tree {
    fn default() -> Self {
        Self::new(0, BTreeMap::default())
    }
}

/// The path down to a leaf during a range delete, with the first key of the next leaf.
struct RangeLeaf {
    steps: Vec<Step>,
    id: PageId,
    next: Option<Vec<u8>>,
}

impl Tree {
    //! Search

    /// Gets the leaf of the `key`.
    ///
    /// # Errors
    /// - The page on the way down to the leaf that is yet to be read.
    fn leaf(&self, key: &[u8]) -> Result<&LeafPage, MissingPage> {
        let mut page: &Page = self.pages.page(self.root)?;
        loop {
            match page {
                Page::Inner(inner) => {
                    page = self.pages.page(inner.children()[inner.child_index(key)])?;
                }
                Page::Leaf(leaf) => return Ok(leaf),
            }
        }
    }

    /// Gets the steps down to the leaf of the `key`, with the leaf.
    ///
    /// # Errors
    /// - The page on the way down to the leaf that is yet to be read.
    fn path(&self, key: &[u8]) -> Result<(Vec<Step>, PageId), MissingPage> {
        self.path_to(key, 0)
    }

    /// Gets the steps down to the page at the `level` on the way to the `key`, with the page.
    ///
    /// # Note
    /// - It gives the root if the root is below the level.
    ///
    /// # Errors
    /// - The page on the way down to the page that is yet to be read.
    fn path_to(&self, key: &[u8], level: u8) -> Result<(Vec<Step>, PageId), MissingPage> {
        let mut steps: Vec<Step> = Vec::default();
        let mut id: PageId = self.root;
        while let Page::Inner(inner) = self.pages.page(id)?
            && inner.level() > level
        {
            let index: usize = inner.child_index(key);
            steps.push(Step { page: id, index });
            id = inner.children()[index];
        }
        Ok((steps, id))
    }

    /// Gets the steps down to the first leaf at or after `start`, the leaf, and the next leaf's key.
    fn range_path(&self, start: Bound<&[u8]>) -> Result<RangeLeaf, MissingPage> {
        let mut steps: Vec<Step> = Vec::default();
        let mut id: PageId = self.root;
        let mut next: Option<&[u8]> = None;
        while let Page::Inner(inner) = self.pages.page(id)? {
            let index: usize = match start {
                Bound::Unbounded => 0,
                Bound::Included(key) | Bound::Excluded(key) => inner.child_index(key),
            };
            if let Some(separator) = inner.keys().get(index) {
                next = Some(separator.as_slice());
            }
            steps.push(Step { page: id, index });
            id = inner.children()[index];
        }
        Ok(RangeLeaf {
            steps,
            id,
            next: next.map(<[u8]>::to_vec),
        })
    }
}

impl Index for Tree {
    type File = StoreFile;
    type Missing = MissingPage;
    type Loaded = LoadedPage;
    type Stored = ValueRun;

    fn version(&self) -> u64 {
        self.version
    }

    fn get_at(
        &self,
        key: &[u8],
        version: u64,
    ) -> Result<Option<IndexEntry<'_, ValueRun>>, MissingPage> {
        let leaf: &LeafPage = self.leaf(key)?;
        Ok(leaf.get(key).and_then(|entry| entry.at(version)))
    }

    fn range_at<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
        version: u64,
    ) -> impl Iterator<Item = Result<(&'a [u8], IndexEntry<'a, ValueRun>), MissingPage>> {
        TreeRange::new(&self.pages, self.root, start, end, direction, version)
    }

    fn missing<'k>(
        &self,
        ranges: &[KeyRange],
        mut keys: impl Iterator<Item = &'k [u8]>,
    ) -> Option<MissingPage> {
        if !self.pages.has_unread() {
            return None;
        }
        let in_ranges: Option<MissingPage> = ranges.iter().find_map(|(start, end)| {
            let (start, end) = (
                start.as_ref().map(Vec::as_slice),
                end.as_ref().map(Vec::as_slice),
            );
            if Bounds::is_empty(start, end) {
                return None;
            }
            let mut entries = self.range(start, end, Direction::Forward);
            entries.find_map(Result::err)
        });
        let in_keys = || keys.find_map(|key| self.leaf(key).err());
        let mut waiting = self.shrunk.iter();
        let in_merges = || waiting.find_map(|(key, level)| self.missing_merge(key, *level));
        in_ranges.or_else(in_keys).or_else(in_merges)
    }

    async fn load(file: &StoreFile, missing: MissingPage) -> Result<LoadedPage, Error> {
        Self::load_page(file, missing).await
    }

    fn add_loaded(&mut self, loaded: LoadedPage) -> Result<(), Error> {
        if !self.pages.is_missing(&loaded.missing) {
            return Ok(());
        }
        if let Page::Leaf(leaf) = &loaded.page
            && leaf.max_version().is_some_and(|max| max > self.version)
        {
            return Err(Error::Corrupt);
        }
        if !self.fits_bounds(loaded.missing.id, &loaded.page) {
            return Err(Error::Corrupt);
        }
        let LoadedPage {
            missing,
            mut page,
            children,
            blocks,
        } = loaded;
        match &mut page {
            Page::Inner(inner) => {
                for block in children {
                    inner.add_child(self.pages.add_unread(block, missing.level - 1).id);
                }
            }
            Page::Leaf(leaf) => self.add_stale(leaf),
        }
        self.pages.add_read(&missing, page, blocks);
        self.trim();
        Ok(())
    }

    fn use_time(missing: &MissingPage) -> u64 {
        missing.used
    }

    fn hold(&self, time: u64) {
        self.pages.hold(time);
    }

    fn release(&self, time: u64) -> bool {
        self.pages.release(time) && self.is_over_cache()
    }

    fn trim(&mut self) {
        Tree::trim(self);
    }

    fn pin(&self) -> u64 {
        self.pins.pin_current();
        self.version
    }

    fn unpin(&self, version: u64) {
        if version == self.version {
            self.pins.unpin_current();
            return;
        }
        let Ok(mut pins) = self.pins.old.lock() else {
            return;
        };
        debug_assert!(pins.contains_key(&version));

        if let Some(count) = pins.get_mut(&version) {
            *count -= 1;
            if *count == 0 {
                pins.remove(&version);
            }
        }
    }

    async fn read_value(
        file: &StoreFile,
        run: ValueRun,
        buffer: &mut Vec<u8>,
    ) -> Result<(), Error> {
        run.read(file, buffer).await
    }

    fn apply(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        debug_assert_eq!(sequence, self.version + 1);
        debug_assert!(
            self.missing(&ranges, keys.keys().map(Vec::as_slice))
                .is_none()
        );

        let horizon: u64 = self.horizon(sequence);
        self.version = sequence;
        self.merge_shrunk();
        self.sweep(horizon);
        for (start, end) in ranges {
            let (start, end) = (
                start.as_ref().map(Vec::as_slice),
                end.as_ref().map(Vec::as_slice),
            );
            self.delete_range(start, end, horizon);
        }
        for (key, value) in keys {
            self.write(&key, value, horizon);
        }
        self.trim();
    }
}

impl Tree {
    //! Memory

    /// Sets the number of bytes that the pages in memory can count for. See [Page::memory_len].
    ///
    /// # Note
    /// - Past it, pages that are as their copy in the file are dropped, those used long ago first.
    /// - Changed pages stay until they're written. See [Tree::early_image].
    /// - A page stays while a page below it is in memory.
    /// - The held pages stay. A read or commit that loads a page holds the others it used.
    /// - Each child of a page in memory counts for some bytes too, even while it's yet to be read.
    pub(crate) fn set_cache_bytes(&mut self, bytes: usize) {
        self.cache_bytes = bytes;
        self.trim();
    }

    /// Sets whether the images compress the large values. See [ValueRun::bytes_of].
    pub(crate) fn set_compress_values(&mut self, compress: bool) {
        self.compress_values = compress;
    }

    /// Checks whether the pages in memory count for more bytes than the tree keeps.
    pub(crate) fn is_over_cache(&self) -> bool {
        self.pages.memory_len() > self.cache_bytes
    }

    /// Gets the number of bytes that the pages in memory count for.
    pub(crate) fn memory_len(&self) -> usize {
        self.pages.memory_len()
    }

    /// Checks whether the count of the bytes that the pages in memory count for is up to date.
    #[cfg(test)]
    pub(crate) fn is_counted(&self) -> bool {
        self.pages.memory_len() == self.pages.pages_len()
    }

    /// Checks whether each page is among the pages that are as it is, for the picks of pages.
    #[cfg(test)]
    pub(crate) fn is_placed(&self) -> bool {
        self.pages.is_placed()
    }

    /// Checks whether the root is a leaf, so the tree has one page.
    #[cfg(test)]
    pub(crate) fn is_root_leaf(&self) -> bool {
        matches!(self.pages.page(self.root), Ok(Page::Leaf(_)))
    }

    /// Gets the number of bytes that an early write brings the pages in memory down to.
    ///
    /// # Note
    /// - It's below the bytes the tree keeps, so an early write makes room for more than one page.
    fn low_mark(&self) -> usize {
        self.cache_bytes / 8 * 7
    }

    /// Drops pages from memory, down to the number of bytes that the tree keeps.
    ///
    /// # Note
    /// - It drops no more pages than that takes. So it takes little time after a small change.
    fn trim(&mut self) {
        self.pages.count_lens();
        self.pages.drop_pages(self.cache_bytes);
    }
}

impl Tree {
    //! Pins

    /// Checks whether a version is pinned.
    #[cfg(test)]
    pub(crate) fn is_pinned(&self) -> bool {
        self.pins.is_pinned()
    }

    /// Gets the oldest version that a read can ask for once the commit with the `sequence` is made.
    fn horizon(&mut self, sequence: u64) -> u64 {
        let current: usize = self.pins.drain_current();
        let old: &mut BTreeMap<u64, usize> =
            self.pins.old.get_mut().expect("tree pins lock poisoned");
        if current > 0 {
            *old.entry(self.version).or_default() += current;
        }
        old.first_key_value()
            .map_or(sequence, |(version, _)| *version)
    }
}

impl Tree {
    //! Write

    /// Inserts the `entries` at the tree's current version and trims pages to the cache budget.
    ///
    /// # Panics
    /// - If a page needed by any key is yet to be loaded.
    pub(crate) fn insert_batch(&mut self, entries: Vec<KeyValue>) {
        debug_assert!(
            self.missing(&[], entries.iter().map(|(key, _)| key.as_slice()))
                .is_none()
        );
        let version: u64 = self.version;
        for (key, value) in entries {
            self.write(&key, Some(value), version);
        }
        self.trim();
    }

    /// Writes the `value` of the `key` at the current version. No value deletes the key.
    ///
    /// # Note
    /// - The versions of the key that no read from the `horizon` on can see are dropped.
    fn write(&mut self, key: &[u8], value: Option<Vec<u8>>, horizon: u64) {
        let Ok((steps, id)) = self.path(key) else {
            return;
        };
        let version: u64 = self.version;
        let Some(Page::Leaf(leaf)) = self.pages.page_mut(id) else {
            return;
        };
        let mut retired: Vec<BlockId> = Vec::default();
        let Some((is_added, stale)) =
            leaf.write_tracked(key, version, value, horizon, &mut retired)
        else {
            return;
        };
        self.pages.retire(retired);
        if let Some(stale) = stale {
            self.queue_stale(stale, key);
        }
        self.touch(&steps, id);
        self.balance(steps, id, key, is_added);
    }

    /// Deletes the keys between the `start` and the `end`.
    ///
    /// # Note
    /// - The versions of the keys that no read from the `horizon` on can see are dropped.
    fn delete_range(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>, horizon: u64) {
        if Bounds::is_empty(start, end) {
            return;
        }
        let version: u64 = self.version;
        let mut cursor: Bound<Vec<u8>> = start.map(<[u8]>::to_vec);
        let mut retired: Vec<BlockId> = Vec::default();
        let mut stale: Vec<(u64, Vec<u8>)> = Vec::default();
        loop {
            let current: Bound<&[u8]> = cursor.as_ref().map(Vec::as_slice);
            let Ok(leaf) = self.range_path(current) else {
                return;
            };
            let changed: Option<Vec<u8>> = match self.pages.page_mut(leaf.id) {
                Some(Page::Leaf(page)) => {
                    page.delete_range(current, end, version, horizon, &mut retired, &mut stale)
                }
                _ => None,
            };
            self.pages.retire(mem::take(&mut retired));
            for (prune_at, key) in stale.drain(..) {
                self.queue_stale(prune_at, &key);
            }
            if let Some(key) = changed {
                self.touch(&leaf.steps, leaf.id);
                self.balance(leaf.steps, leaf.id, &key, false);
            }
            match leaf.next {
                Some(key) if !Bounds::is_empty(Bound::Included(key.as_slice()), end) => {
                    cursor = Bound::Included(key);
                }
                _ => return,
            }
        }
    }

    /// Queues the `key` to prune at the `version`, unless it is already queued.
    fn queue_stale(&mut self, version: u64, key: &[u8]) {
        if !self.stale_keys.contains(key) {
            let key: Vec<u8> = key.to_vec();
            self.stale_keys.insert(key.clone());
            self.stale.push(Reverse((version, key)));
        }
    }

    /// Drops the old values of keys that were kept for pins no read from the `horizon` on has.
    fn sweep(&mut self, horizon: u64) {
        while let Some(Reverse((version, _))) = self.stale.peek()
            && *version <= horizon
        {
            if let Some(Reverse((_, key))) = self.stale.pop() {
                self.stale_keys.remove(&key);
                self.prune(&key, horizon);
            }
        }
    }

    /// Drops the versions of the `key` that no read from the `horizon` on can see.
    ///
    /// # Note
    /// - A key in a leaf that is yet to be read is left. The leaf's keys are queued once it's read.
    fn prune(&mut self, key: &[u8], horizon: u64) {
        let Ok((steps, id)) = self.path(key) else {
            return;
        };
        let mut retired: Vec<BlockId> = Vec::default();
        let (is_pruned, next_stale): (bool, Option<u64>) = match self.pages.page_mut(id) {
            Some(Page::Leaf(leaf)) => {
                let is_pruned: bool = leaf.prune(key, horizon, &mut retired);
                let next_stale: Option<u64> = leaf.get(key).and_then(LeafEntry::stale_version);
                (is_pruned, next_stale)
            }
            _ => (false, None),
        };
        self.pages.retire(retired);
        if let Some(version) = next_stale {
            self.queue_stale(version, key);
        }
        if is_pruned {
            self.touch(&steps, id);
            self.balance(steps, id, key, false);
        }
    }

    /// Marks the page with the `id` at the end of the `steps` as changed, with each page above it.
    ///
    /// # Note
    /// - A page above names the blocks of the one below, so a checkpoint writes it as well.
    fn touch(&mut self, steps: &[Step], id: PageId) {
        for step in steps {
            self.pages.touch(step.page);
        }
        self.pages.touch(id);
    }
}

impl Tree {
    //! Balance

    /// Balances the page with the `id` at the end of the `steps`.
    ///
    /// # Note
    /// - It splits a page that is too large, and merges one that is too small.
    /// - The steps are on the way down to the `key`.
    /// - The key's entry was `added` if a write just added it to the page.
    fn balance(&mut self, steps: Vec<Step>, id: PageId, key: &[u8], added: bool) {
        let Ok(page) = self.pages.page(id) else {
            return;
        };
        let len: usize = page.encoded_len();
        if len > Page::MAX_LEN {
            let cuts: Vec<usize> = page.cuts_over_max(added.then_some(key));
            if !cuts.is_empty() {
                self.split(steps, id, &cuts, key, added);
            }
        } else if steps.is_empty() {
            self.shrink_root();
        } else if len < Page::MIN_LEN {
            self.merge(steps, key, added);
        }
    }

    /// Splits the page with the `id` at the end of the `steps` at the `cuts`.
    ///
    /// # Note
    /// - The new pages go after it in its parent. A new root is made for a root that splits.
    /// - The steps are on the way down to the `key`.
    /// - The key's entry was `added` if a write just added it to the page.
    fn split(&mut self, mut steps: Vec<Step>, id: PageId, cuts: &[usize], key: &[u8], added: bool) {
        let Some(page) = self.pages.page_mut(id) else {
            return;
        };
        let pages: Vec<(Vec<u8>, Page)> = page.split(cuts, added.then_some(key));
        let children: Vec<(Vec<u8>, PageId)> = pages
            .into_iter()
            .map(|(key, page)| (key, self.pages.add(page)))
            .collect();
        let step: Step = steps.pop().unwrap_or_else(|| self.grow_root());
        if let Some(Page::Inner(parent)) = self.pages.page_mut(step.page) {
            parent.insert(step.index, children);
        }
        self.balance(steps, step.page, key, false);
    }

    /// Makes a new root with the old root as its only child, and gives the step down to it.
    ///
    /// # Panics
    /// - If the old root is at the highest level, which a file can't hold.
    fn grow_root(&mut self) -> Step {
        let level: u8 = self.pages.level(self.root) + 1;
        let root: Page = Page::Inner(InnerPage::new(self.root, level));
        self.root = self.pages.add(root);
        Step {
            page: self.root,
            index: 0,
        }
    }

    /// Merges the page at the end of the `steps` with a sibling, if the two fit in one page.
    ///
    /// # Note
    /// - The steps are on the way down to the `key`.
    /// - A page whose sibling is yet to be read waits for the next commit, which reads it first.
    /// - A page that the key's entry was just `added` to doesn't wait, since it grows.
    fn merge(&mut self, mut steps: Vec<Step>, key: &[u8], added: bool) {
        let Some(step) = steps.pop() else {
            return;
        };
        match self.merge_index(step) {
            Ok(Some(index)) => self.merge_at(steps, step, index, key),
            Err(sibling) if !added => self.shrunk.push((key.to_vec(), sibling.level)),
            _ => {}
        }
    }

    /// Merges the child at the `index` of the page of the `step` with the child after it.
    ///
    /// # Note
    /// - The `steps` lead to the page of the step, on the way down to the `key`.
    /// - Each page down to the merged one is marked as changed.
    fn merge_at(&mut self, steps: Vec<Step>, step: Step, index: usize, key: &[u8]) {
        let Some(Page::Inner(parent)) = self.pages.page_mut(step.page) else {
            return;
        };
        let (separator, right): (Vec<u8>, PageId) = parent.remove(index);
        let left: PageId = parent.children()[index];
        if let Some(right) = self.pages.remove(right)
            && let Some(left) = self.pages.page_mut(left)
        {
            left.merge(separator, right);
        }
        self.touch(&steps, step.page);
        self.pages.touch(left);
        self.balance(steps, step.page, key, false);
    }

    /// Gets the index of the child of the `step` that merges with the child after it.
    ///
    /// # Note
    /// - It tries the child after the step's child first, then the child before it.
    /// - It gives nothing if the parent has one child, or if neither sibling fits in one page.
    ///
    /// # Errors
    /// - The sibling that is yet to be read, if no loaded sibling fits.
    fn merge_index(&self, step: Step) -> Result<Option<usize>, MissingPage> {
        let Ok(Page::Inner(parent)) = self.pages.page(step.page) else {
            return Ok(None);
        };
        let Some(last) = parent.keys().len().checked_sub(1) else {
            return Ok(None);
        };
        let mut missing: Option<MissingPage> = None;
        if step.index <= last {
            match self.can_merge(parent, step.index) {
                Ok(true) => return Ok(Some(step.index)),
                Ok(false) => {}
                Err(page) => missing = Some(page),
            }
        }
        if let Some(left) = step.index.checked_sub(1) {
            match self.can_merge(parent, left) {
                Ok(true) => return Ok(Some(left)),
                Ok(false) => {}
                Err(page) => missing = missing.or(Some(page)),
            }
        }
        missing.map_or(Ok(None), Err)
    }

    /// Checks whether the child at the `index` of the `parent` fits in one page with the next one.
    ///
    /// # Errors
    /// - The child of the two that is yet to be read.
    fn can_merge(&self, parent: &InnerPage, index: usize) -> Result<bool, MissingPage> {
        let left: &Page = self.pages.page(parent.children()[index])?;
        let right: &Page = self.pages.page(parent.children()[index + 1])?;
        Ok(left.merged_len(&parent.keys()[index], right) <= Page::MAX_LEN)
    }

    /// Gets a page that is yet to be read, which the page that waits to merge needs.
    ///
    /// # Note
    /// - The page that waits is the one at the `level` on the way down to the `key`.
    /// - It needs each page on the way down to it, and the sibling that it merges with.
    /// - It needs no sibling if it's no longer too small.
    fn missing_merge(&self, key: &[u8], level: u8) -> Option<MissingPage> {
        let (steps, id): (Vec<Step>, PageId) = match self.path_to(key, level) {
            Ok(path) => path,
            Err(missing) => return Some(missing),
        };
        let page: &Page = self.pages.page(id).ok()?;
        let is_small: bool = page.level() == level && page.encoded_len() < Page::MIN_LEN;
        let step: &Step = steps.last().filter(|_| is_small)?;
        self.merge_index(*step).err()
    }

    /// Merges each page that waits to merge with its sibling, now that the sibling is read.
    ///
    /// # Note
    /// - A page stays as it is if it's no longer too small, or if the two don't fit in one page.
    fn merge_shrunk(&mut self) {
        for (key, level) in mem::take(&mut self.shrunk) {
            if let Ok((steps, id)) = self.path_to(&key, level)
                && self.pages.level(id) == level
            {
                self.balance(steps, id, &key, false);
            }
        }
    }

    /// Replaces the root with its child while the root is an inner page with one child.
    fn shrink_root(&mut self) {
        while let Ok(Page::Inner(root)) = self.pages.page(self.root)
            && root.children().len() == 1
        {
            let child: PageId = root.children()[0];
            self.pages.remove(self.root);
            self.root = child;
        }
    }
}

impl Tree {
    //! Images

    /// Captures a snapshot of changed pages under the tree's read lock, ready to encode off-lock.
    ///
    /// # Note
    /// - Call [ImagePlan::encode] after releasing the tree lock so commits don't wait for encoding.
    pub(crate) fn plan_image(&self) -> ImagePlan {
        let clock: u64 = self.pages.clock();
        let retired: Vec<BlockId> = self.pages.retired().to_vec();
        let root: PlanNode = self.plan_node(self.root);
        ImagePlan::new(self.version, clock, retired, root, self.compress_values)
    }

    /// Encodes each page that changed since it was saved into new blocks of the `alloc`.
    ///
    /// # Note
    /// - The `alloc` gets a number of blocks, and gives the first of that many free ones in a row.
    /// - Each large value that no checkpoint wrote gets new blocks of the `alloc` as well.
    /// - The image's map of the free blocks is yet to be added.
    /// - Save the image once its checkpoint is on disk. If the checkpoint fails, retire its blocks.
    #[cfg(test)]
    pub(crate) fn image(&self, alloc: impl FnMut(u64) -> BlockId) -> TreeImage {
        self.plan_image().encode(alloc)
    }

    /// Captures the page with the `id` and its changed children into a [PlanNode].
    fn plan_node(&self, id: PageId) -> PlanNode {
        let Some(page) = self.pages.peek_arc(id) else {
            return PlanNode::Unchanged(self.pages.blocks(id)[0]);
        };
        if !self.pages.is_changed(id) {
            return PlanNode::Unchanged(self.pages.blocks(id)[0]);
        }
        let children: Vec<PlanNode> = match page.as_ref() {
            Page::Inner(inner) => inner
                .children()
                .iter()
                .map(|child| self.plan_node(*child))
                .collect(),
            Page::Leaf(_) => Vec::default(),
        };
        PlanNode::Changed {
            id,
            page,
            old_blocks: self.pages.blocks(id).to_vec(),
            children,
        }
    }

    /// Gives each page of the `image` its new blocks, once the image's checkpoint is on disk.
    ///
    /// # Note
    /// - It gives the blocks that no checkpoint on disk names now, which are free.
    /// - It saves the image at once. See [Tree::start_save] for a save in parts.
    ///
    /// # Panics
    /// - If another image was saved since this one was made.
    pub(crate) fn save(&mut self, image: TreeImage) -> Vec<BlockId> {
        let mut save: ImageSave = ImageSave::new(image);
        self.start_save(&mut save);
        while !save.is_done() {
            self.save_pages(&mut save, ImageSave::PART_PAGES);
        }
        self.end_save(save)
    }

    /// Starts the `save` of an image, once the image's checkpoint is on disk.
    ///
    /// # Note
    /// - It gives each large value its run. The pages are saved a part at a time after it.
    /// - Reads and commits can go on between two parts. See [Tree::save_pages].
    /// - Once each page is saved, end it with [Tree::end_save].
    ///
    /// # Panics
    /// - If another image was saved since this one was made.
    pub(crate) fn start_save(&mut self, save: &mut ImageSave) {
        save.add_free(self.pages.take_retired(save.retired()));
        for value in save.take_values() {
            self.save_run(value);
        }
    }

    /// Gives up to `count` pages of the `save` their new blocks.
    ///
    /// # Note
    /// - A page that changed since the image stays changed. See [PageTable::save].
    pub(crate) fn save_pages(&mut self, save: &mut ImageSave, count: usize) {
        let time: u64 = save.clock();
        for (id, blocks) in save.take_pages(count) {
            save.add_free(self.pages.save(id, time, blocks));
        }
    }

    /// Ends the `save`, once each of its pages is saved.
    ///
    /// # Note
    /// - It drops pages past the bytes the tree keeps.
    /// - It gives the blocks that no checkpoint on disk names now, which are free.
    pub(crate) fn end_save(&mut self, save: ImageSave) -> Vec<BlockId> {
        debug_assert!(save.is_done());
        self.trim();
        save.into_free()
    }

    /// Gives the large value of the `value` image its run, unless the tree dropped the value.
    ///
    /// # Note
    /// - The run of a dropped value is retired, since the checkpoint on disk names it.
    ///
    /// # Panics
    /// - If the leaf of the value's key is yet to be read. A changed page stays until it's saved.
    fn save_run(&mut self, value: ValueImage) {
        let path: Result<(Vec<Step>, PageId), MissingPage> = self.path(&value.key);
        debug_assert!(path.is_ok());

        let Ok((_, id)) = path else {
            return;
        };
        let is_saved: bool = match self.pages.page_mut(id) {
            Some(Page::Leaf(leaf)) => leaf.save_run(&value.key, value.version, value.run),
            _ => false,
        };
        if !is_saved {
            self.pages.retire(value.run.blocks());
        }
    }

    /// Retires the new `blocks` of an image whose checkpoint failed.
    ///
    /// # Note
    /// - The checkpoint may be on disk even so. The blocks are free once the next one is.
    pub(crate) fn retire(&mut self, blocks: Vec<BlockId>) {
        self.pages.retire(blocks);
    }

    /// Gets the number of bytes of the values in the leaves that were read.
    #[cfg(test)]
    pub(crate) fn bytes_len(&self) -> usize {
        let mut ids: Vec<PageId> = vec![self.root];
        let mut len: usize = 0;
        while let Some(id) = ids.pop() {
            match self.pages.page(id) {
                Ok(Page::Inner(inner)) => ids.extend(inner.children()),
                Ok(Page::Leaf(leaf)) => len += leaf.bytes_len(),
                Err(_) => {}
            }
        }
        len
    }

    /// Gets the blocks that the tree holds: its pages', its runs' and the retired ones.
    ///
    /// # Panics
    /// - If a page is yet to be read.
    #[cfg(test)]
    pub(crate) fn held_blocks(&self) -> Vec<BlockId> {
        let mut blocks: Vec<BlockId> = self.pages.held_blocks();
        let mut ids: Vec<PageId> = vec![self.root];
        while let Some(id) = ids.pop() {
            match self.pages.page(id) {
                Ok(Page::Inner(inner)) => ids.extend(inner.children()),
                Ok(Page::Leaf(leaf)) => blocks.extend(leaf.runs().flat_map(|run| run.blocks())),
                Err(missing) => panic!("a page is yet to be read: {missing:?}"),
            }
        }
        blocks
    }

    /// Gets the disk block ranges held by the root page and its large values.
    pub(crate) fn root_runs(&self) -> Vec<Range<u64>> {
        let mut runs: Vec<Range<u64>> = self
            .pages
            .blocks(self.root)
            .iter()
            .map(|block| block.index()..block.index() + 1)
            .collect();
        if let Some(Page::Leaf(leaf)) = self.pages.peek(self.root) {
            for run in leaf.runs() {
                let start: u64 = run.first().index();
                runs.push(start..start + ValueRun::blocks_for(run.len()));
            }
        }
        runs
    }

    /// Touches up to `budget` highest-block unchanged pages above `min_block` and collects runs.
    ///
    /// # Errors
    /// - The next [MissingPage] that must be loaded to continue scanning the tree.
    pub(crate) fn compact_step(
        &mut self,
        min_block: u64,
        budget: usize,
        runs: &mut Vec<(Vec<u8>, u64, ValueRun)>,
    ) -> Result<usize, MissingPage> {
        let mut candidates: Vec<(u64, Vec<Step>, PageId)> = Vec::default();
        let mut stack: Vec<(Vec<Step>, PageId)> = vec![(Vec::default(), self.root)];
        while let Some((steps, id)) = stack.pop() {
            let page: &Page = self.pages.page(id)?;
            if let Some(max_block) = self.pages.blocks(id).iter().map(|b| b.index()).max()
                && max_block > min_block
                && !self.pages.is_changed(id)
            {
                candidates.push((max_block, steps.clone(), id));
            }
            match page {
                Page::Leaf(leaf) => leaf.stored_runs_from(min_block + 1, runs),
                Page::Inner(inner) => {
                    for (index, child) in inner.children().iter().enumerate().rev() {
                        let mut child_steps: Vec<Step> = steps.clone();
                        child_steps.push(Step { page: id, index });
                        stack.push((child_steps, *child));
                    }
                }
            }
        }
        candidates.sort_unstable_by_key(|entry| Reverse(entry.0));
        candidates.truncate(budget);
        runs.sort_unstable_by_key(|entry| Reverse(entry.2.first()));
        runs.truncate(budget.max(1));
        let touched: usize = candidates.len();
        for (_, steps, id) in candidates {
            self.touch(&steps, id);
        }
        Ok(touched)
    }

    /// Gets the height of the tree, in pages from the root to a leaf.
    pub(crate) fn height(&self) -> usize {
        self.pages.level(self.root) as usize + 1
    }

    /// Replaces a stored `old` run of `key` at `version` with `new`, retiring `old`.
    pub(crate) fn replace_run(
        &mut self,
        key: &[u8],
        version: u64,
        old: ValueRun,
        new: ValueRun,
    ) -> bool {
        let Ok((steps, id)) = self.path(key) else {
            return false;
        };
        let replaced: bool = match self.pages.page_mut(id) {
            Some(Page::Leaf(leaf)) => leaf.replace_run(key, version, old, new),
            _ => false,
        };
        if replaced {
            self.pages.retire(old.blocks());
            self.touch(&steps, id);
        }
        replaced
    }
}

impl Tree {
    //! Early Writes

    /// Gets the number of early images that bring the pages down to the low mark.
    ///
    /// # Note
    /// - It's zero unless the pages are over the bytes the tree keeps.
    /// - Each image takes pages that count for about `most` bytes. See [Tree::early_image].
    ///
    /// # Panics
    /// - If `most` is zero.
    pub(crate) fn early_images(&self, most: usize) -> usize {
        debug_assert!(most > 0);

        if !self.is_over_cache() || self.pages.is_early_stuck() {
            return 0;
        }
        (self.pages.memory_len() - self.low_mark()).div_ceil(most.max(1))
    }

    /// Captures changed pages for an early write under the tree's read lock, to encode off-lock.
    pub(crate) fn plan_early_image(&self, most: usize) -> Option<EarlyPlan> {
        let excess: usize = self.pages.memory_len().checked_sub(self.low_mark())?;
        if excess == 0 {
            return None;
        }
        let pages: Vec<PageId> = self.pages.changed_pages(excess.min(most));
        if pages.is_empty() {
            return None;
        }
        let nodes: Vec<PlanNode> = pages.into_iter().map(|id| self.plan_node(id)).collect();
        let compress: bool = self.compress_values;
        Some(EarlyPlan::new(
            self.version,
            self.pages.clock(),
            nodes,
            compress,
        ))
    }

    /// Encodes changed pages into new blocks of the `alloc`, if pages are over the low mark.
    ///
    /// # Note
    /// - It takes the least recently used ones first. See [PageTable::changed_pages].
    /// - It stops once the rest are down to the low mark, or the ones it took count for `most`.
    /// - So the tree is locked for a short time, even with a large cache.
    /// - It takes leaves, and inner pages with no child in memory. Each can be dropped once saved.
    /// - A leaf without entries isn't written early.
    /// - The image has no map. Save it with [Tree::save_early] once its pages are written.
    #[cfg(test)]
    pub(crate) fn early_image(
        &self,
        most: usize,
        alloc: impl FnMut(u64) -> BlockId,
    ) -> Option<TreeImage> {
        self.plan_early_image(most).map(|plan| plan.encode(alloc))
    }

    /// Gives each page of the early `image` its new blocks, once they're written.
    ///
    /// # Note
    /// - A page that changed since the image keeps its old blocks. The new ones are retired.
    /// - Else its old blocks are retired, and the next checkpoint names its new ones.
    /// - The pages above a changed page changed with it, so that checkpoint writes them.
    /// - Then the pages can be dropped from memory.
    pub(crate) fn save_early(&mut self, image: TreeImage) {
        let time: u64 = image.clock();
        let (pages, values): (Vec<PageImage>, Vec<ValueImage>) = image.into_parts();
        for page in pages {
            self.pages.save_early(page.id, time, page.blocks);
        }
        for value in values {
            self.save_run(value);
        }
        self.trim();
    }
}

impl Tree {
    //! Read

    /// Reads the root of the tree of the `file` from its first block, as of the `version`.
    ///
    /// # Note
    /// - The other pages are read once a read or commit needs them. See [Tree::load_page].
    /// - The pages are saved, in the blocks they're read from.
    /// - Their old values are dropped at the next commit, since no read can see them.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the root page isn't whole.
    pub(crate) async fn read(
        file: &impl BlockFile,
        root: BlockId,
        version: u64,
    ) -> Result<Self, Error> {
        let mut tree: Self = Self::without_pages(version);
        let (page, children, blocks): ReadPage = Self::read_page(file, root).await?;
        let missing: MissingPage = tree.pages.add_unread(root, page.level());
        tree.root = missing.id;
        tree.add_loaded(LoadedPage {
            missing,
            page,
            children,
            blocks,
        })?;
        Ok(tree)
    }

    /// Reads the tree of the `file` as [Tree::read] does, then reads every other page.
    #[cfg(test)]
    pub(crate) async fn read_all(
        file: &impl BlockFile,
        root: BlockId,
        version: u64,
    ) -> Result<Self, Error> {
        let mut tree: Self = Self::read(file, root, version).await?;
        while let Some(missing) = tree.pages.unread() {
            let loaded: LoadedPage = Self::load_page(file, missing).await?;
            tree.add_loaded(loaded)?;
        }
        Ok(tree)
    }

    /// Reads the `missing` page from the `file`, to add to the tree.
    ///
    /// # Note
    /// - Its large values stay in the file. A read reads them from there.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the page isn't whole, or isn't at the level of the missing one.
    pub(crate) async fn load_page(
        file: &impl BlockFile,
        missing: MissingPage,
    ) -> Result<LoadedPage, Error> {
        let (page, children, blocks): ReadPage = Self::read_page(file, missing.block).await?;
        if page.level() != missing.level {
            return Err(Error::Corrupt);
        }
        Ok(LoadedPage {
            missing,
            page,
            children,
            blocks,
        })
    }

    /// Reads the page that starts at the `first` block of the `file`.
    ///
    /// # Note
    /// - It gives the page, the first block of each of its children, and its own blocks.
    ///
    /// # Errors
    /// - [Error::Corrupt] if the page isn't whole.
    pub(crate) async fn read_page(
        file: &impl BlockFile,
        first: BlockId,
    ) -> Result<ReadPage, Error> {
        if first.index() < StoreHeader::END {
            return Err(Error::Corrupt);
        }
        let (bytes, blocks): (Vec<u8>, Vec<BlockId>) = BlockChain::read(file, first).await?;
        if blocks.iter().any(|block| block.index() < StoreHeader::END) {
            return Err(Error::Corrupt);
        }
        let (page, children): (Page, Vec<BlockId>) = Page::decode(&bytes).ok_or(Error::Corrupt)?;
        match &page {
            Page::Leaf(leaf) => {
                let mut runs = leaf.runs().peekable();
                if runs.peek().is_some() {
                    let file_blocks: u64 = file.blocks().await?;
                    let mut used: BlockRuns = BlockRuns::default();
                    for block in &blocks {
                        used.insert(block.index()..block.index() + 1);
                    }
                    for run in runs {
                        let start: u64 = run.first().index();
                        let end: u64 = start
                            .checked_add(ValueRun::blocks_for(run.len()))
                            .ok_or(Error::Corrupt)?;
                        if end > file_blocks || used.is_overlapping(&(start..end)) {
                            return Err(Error::Corrupt);
                        }
                        used.insert(start..end);
                    }
                }
            }
            Page::Inner(_) => {
                if blocks.len() <= 4 {
                    if children.iter().any(|child| blocks.contains(child)) {
                        return Err(Error::Corrupt);
                    }
                } else {
                    let own: HashSet<BlockId> = blocks.iter().copied().collect();
                    if children.iter().any(|child| own.contains(child)) {
                        return Err(Error::Corrupt);
                    }
                }
            }
        }
        Ok((page, children, blocks))
    }

    /// Checks whether the keys of `page` lie within the separator bounds of `id`.
    fn fits_bounds(&self, id: PageId, page: &Page) -> bool {
        if id == self.root {
            return true;
        }
        let (first, last, is_inner): (&[u8], &[u8], bool) = match page {
            Page::Leaf(leaf) => {
                let (Some(first), Some(last)) = (leaf.entries().first(), leaf.entries().last())
                else {
                    return true;
                };
                (&first.key, &last.key, false)
            }
            Page::Inner(inner) => {
                let (Some(first), Some(last)) = (inner.keys().first(), inner.keys().last()) else {
                    return true;
                };
                (first, last, true)
            }
        };
        let mut current: PageId = self.root;
        let (mut low, mut high): (Option<&[u8]>, Option<&[u8]>) = (None, None);
        while current != id {
            let Some(Page::Inner(inner)) = self.pages.peek(current) else {
                return false;
            };
            let index: usize = inner.child_index(first);
            if let Some(left) = index.checked_sub(1) {
                low = Some(inner.keys()[left].as_slice());
            }
            if let Some(right) = inner.keys().get(index) {
                high = Some(right.as_slice());
            }
            current = inner.children()[index];
        }
        let low_ok: bool = !is_inner || low.is_none_or(|low| first > low);
        let high_ok: bool = high.is_none_or(|high| last < high);
        low_ok && high_ok
    }

    /// Queues the keys of the `leaf` with old values, to drop those values.
    ///
    /// # Note
    /// - A leaf that was read can have old values that no read can see now.
    fn add_stale(&mut self, leaf: &LeafPage) {
        for entry in leaf.entries() {
            if let Some(version) = entry.stale_version() {
                self.queue_stale(version, &entry.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BlockAllocator, FreeMap, MapImage, MemoryFile, StoreHeader};
    use crate::store::suite::{Random, block_on};
    use crate::{Bounds, Committed, IndexValue};

    /// The version and value of each key, as a tree should have them.
    type Model = BTreeMap<Vec<u8>, (u64, Vec<u8>)>;

    /// An entry as its key, version and value.
    type Entry<'a> = (&'a [u8], u64, Vec<u8>);

    /// Checks the pages under the page with the `id`, and gives their depth.
    ///
    /// # Note
    /// - Each key is at least the `low` key and below the `high` key.
    fn audit(tree: &Tree, id: PageId, low: Option<&[u8]>, high: Option<&[u8]>) -> usize {
        let page: &Page = tree.pages.page(id).unwrap();
        assert!(page.cuts(None).is_empty(), "page: {id:?}");
        let is_in =
            |key: &[u8]| low.is_none_or(|low| key >= low) && high.is_none_or(|high| key < high);
        match page {
            Page::Leaf(leaf) => {
                let keys: Vec<&[u8]> = leaf
                    .entries()
                    .iter()
                    .map(|entry| entry.key.as_slice())
                    .collect();
                assert!(keys.is_sorted_by(|a, b| a < b), "page: {id:?}");
                assert!(keys.iter().all(|key| is_in(key)), "page: {id:?}");
                1
            }
            Page::Inner(inner) => {
                let is_saved = |child: &PageId| !tree.pages.is_changed(*child);
                let is_closed: bool = inner.children().iter().all(is_saved);
                assert!(tree.pages.is_changed(id) || is_closed, "page: {id:?}");
                audit_inner(tree, inner, low, high) + 1
            }
        }
    }

    /// Checks the children of the `inner` page and their pages, and gives their depth.
    fn audit_inner(
        tree: &Tree,
        inner: &InnerPage,
        low: Option<&[u8]>,
        high: Option<&[u8]>,
    ) -> usize {
        let keys: &[Vec<u8>] = inner.keys();
        assert_eq!(inner.children().len(), keys.len() + 1);
        assert!(keys.is_sorted_by(|a, b| a < b));
        let depths: Vec<usize> = (0..inner.children().len())
            .map(|index| {
                let low: Option<&[u8]> = index.checked_sub(1).map_or(low, |at| Some(&keys[at]));
                let high: Option<&[u8]> = keys.get(index).map_or(high, |key| Some(key));
                audit(tree, inner.children()[index], low, high)
            })
            .collect();
        assert!(
            depths.iter().all(|depth| *depth == depths[0]),
            "depths: {depths:?}"
        );
        depths[0]
    }

    /// Gets the entries of the `model` between the `start` and the `end`, in the `direction`.
    fn model_range<'a>(
        model: &'a Model,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
    ) -> Vec<Entry<'a>> {
        let entries = model.range::<[u8], _>((start, end));
        let entries =
            entries.map(|(key, (version, value))| (key.as_slice(), *version, value.clone()));
        match direction {
            Direction::Forward => entries.collect(),
            Direction::Reverse => entries.rev().collect(),
        }
    }

    /// Gets the bytes of the `value`, from the `file` if they're stored there.
    fn bytes(value: IndexValue<ValueRun>, file: &MemoryFile) -> Vec<u8> {
        match value {
            IndexValue::Bytes(bytes) => bytes.to_vec(),
            IndexValue::Stored(run) => {
                let mut buffer: Vec<u8> = Vec::default();
                block_on(run.read(file, &mut buffer)).unwrap();
                buffer
            }
        }
    }

    /// Gets the entries of the `tree` between the `start` and the `end`, in the `direction`.
    ///
    /// # Note
    /// - The values that are stored are read from the `file`.
    fn tree_range<'a>(
        tree: &'a Tree,
        file: &MemoryFile,
        (start, end): (Bound<&'a [u8]>, Bound<&'a [u8]>),
        direction: Direction,
        version: u64,
    ) -> Vec<Entry<'a>> {
        tree.range_at(start, end, direction, version)
            .map(Result::unwrap)
            .map(|(key, entry)| (key, entry.version, bytes(entry.value, file)))
            .collect()
    }

    /// Checks the `tree` as [check_in] does, for a tree with no values in a file.
    fn check(tree: &Tree, model: &Model, version: u64) {
        check_in(tree, &MemoryFile::new(), model, version);
    }

    /// Checks the pages of the `tree`, and that it has the `model`'s entries as of the `version`.
    ///
    /// # Note
    /// - The values that are stored are read from the `file`.
    fn check_in(tree: &Tree, file: &MemoryFile, model: &Model, version: u64) {
        audit(tree, tree.root, None, None);
        for direction in [Direction::Forward, Direction::Reverse] {
            let all: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
            let expected: Vec<Entry> = model_range(model, all.0, all.1, direction);
            let entries: Vec<Entry> = tree_range(tree, file, all, direction, version);
            assert_eq!(entries, expected, "version: {version}, {direction:?}");
        }
        for (key, (written, value)) in model {
            let found: Option<IndexEntry<ValueRun>> = tree.get_at(key, version).unwrap();
            let found: Option<(u64, Vec<u8>)> =
                found.map(|found| (found.version, bytes(found.value, file)));
            let expected: Option<(u64, Vec<u8>)> = Some((*written, value.clone()));
            assert_eq!(found, expected, "version: {version}, key: {key:?}");
        }
    }

    /// Gets the entries of the leaves under the page with the `id`, in key order.
    fn leaf_entries(tree: &Tree, id: PageId) -> Vec<&LeafEntry> {
        match tree.pages.page(id).unwrap() {
            Page::Leaf(leaf) => leaf.entries().iter().collect(),
            Page::Inner(inner) => {
                let children = inner.children().iter();
                children
                    .flat_map(|child| leaf_entries(tree, *child))
                    .collect()
            }
        }
    }

    /// Gets the number of versions of the entries of the `tree`.
    fn versions(tree: &Tree) -> usize {
        leaf_entries(tree, tree.root)
            .iter()
            .map(|entry| entry.len())
            .sum()
    }

    /// Applies a commit to the `model`. It deletes the `ranges`, then writes the `keys`.
    fn apply_to_model(model: &mut Model, version: u64, ranges: &[KeyRange], keys: &KeyWrites) {
        for range in ranges {
            let deleted: Vec<Vec<u8>> = model
                .range(range.clone())
                .map(|(key, _)| key.clone())
                .collect();
            for key in deleted {
                model.remove(&key);
            }
        }
        for (key, value) in keys {
            match value {
                Some(value) => model.insert(key.clone(), (version, value.clone())),
                None => model.remove(key),
            };
        }
    }

    /// Gets a random key of the `model`, unless it's empty.
    fn model_key(random: &mut Random, model: &Model) -> Option<Vec<u8>> {
        let index: usize = random.next_below(model.len().max(1));
        model.keys().nth(index).cloned()
    }

    /// Makes a random key. It often starts with a key of the `model`, and is long now and then.
    fn random_key(random: &mut Random, model: &Model) -> Vec<u8> {
        let len: usize = match random.next_below(50) {
            0 => 300 + random.next_below(3000),
            _ => 1 + random.next_below(8),
        };
        let mut key: Vec<u8> = match random.next_below(2) {
            0 => model_key(random, model).unwrap_or_default(),
            _ => Vec::default(),
        };
        key.extend((0..len).map(|_| [0, 1, 2, 0xff][random.next_below(4)]));
        key
    }

    /// Makes a random value, which is large now and then.
    fn random_value(random: &mut Random) -> Vec<u8> {
        let len: usize = match random.next_below(30) {
            0 => 1000 + random.next_below(8000),
            _ => random.next_below(120),
        };
        vec![random.next_below(256) as u8; len]
    }

    /// Makes a random commit, of deleted ranges and written keys.
    fn random_commit(random: &mut Random, model: &Model) -> (Vec<KeyRange>, KeyWrites) {
        let mut ranges: Vec<KeyRange> = Vec::default();
        let mut keys: KeyWrites = KeyWrites::default();
        for _ in 0..1 + random.next_below(20) {
            match random.next_below(40) {
                0 => ranges.extend(narrow_range(random, model)),
                1..=6 => {
                    let key: Vec<u8> = model_key(random, model).unwrap_or_default();
                    keys.insert(key, None);
                }
                7..=14 => {
                    let key: Vec<u8> = model_key(random, model).unwrap_or_default();
                    keys.insert(key, Some(random_value(random)));
                }
                _ => {
                    keys.insert(random_key(random, model), Some(random_value(random)));
                }
            }
        }
        (ranges, keys)
    }

    /// Makes a random range from a key of the `model` to one a few keys after it, if it has keys.
    fn narrow_range(random: &mut Random, model: &Model) -> Option<KeyRange> {
        let index: usize = random.next_below(model.len().max(1));
        let mut keys = model.keys().skip(index);
        let start: Vec<u8> = keys.next()?.clone();
        let end: Vec<u8> = keys.nth(random.next_below(10))?.clone();
        Some((Bound::Included(start), Bound::Excluded(end)))
    }

    /// Makes a random bound.
    fn random_bound(random: &mut Random, model: &Model) -> Bound<Vec<u8>> {
        let key: Vec<u8> = match random.next_below(2) {
            0 => model_key(random, model).unwrap_or_default(),
            _ => random_key(random, model),
        };
        match random.next_below(5) {
            0 => Bound::Unbounded,
            1 | 2 => Bound::Included(key),
            _ => Bound::Excluded(key),
        }
    }

    /// Makes a random range that isn't empty.
    fn random_range(random: &mut Random, model: &Model) -> KeyRange {
        loop {
            let (start, end): KeyRange = (random_bound(random, model), random_bound(random, model));
            if !Bounds::is_empty(
                start.as_ref().map(Vec::as_slice),
                end.as_ref().map(Vec::as_slice),
            ) {
                return (start, end);
            }
        }
    }

    /// Pins or unpins a version of the `tree` now and then. A pin keeps a copy of the `model`.
    fn random_pins(random: &mut Random, tree: &Tree, model: &Model, pins: &mut Vec<(u64, Model)>) {
        match random.next_below(15) {
            0 => pins.push((tree.pin(), model.clone())),
            1 if !pins.is_empty() => {
                let (version, _): (u64, Model) = pins.remove(random.next_below(pins.len()));
                tree.unpin(version);
            }
            _ => {}
        }
    }

    /// Checks that ranges between random bounds of the `tree` match the `model`.
    fn check_ranges(random: &mut Random, tree: &Tree, model: &Model) {
        for _ in 0..20 {
            let (start, end): KeyRange = random_range(random, model);
            let start: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
            let end: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
            for direction in [Direction::Forward, Direction::Reverse] {
                let expected: Vec<Entry> = model_range(model, start, end, direction);
                let entries: Vec<Entry> = tree_range(
                    tree,
                    &MemoryFile::new(),
                    (start, end),
                    direction,
                    tree.version,
                );
                assert_eq!(entries, expected, "{start:?}..{end:?}, {direction:?}");
            }
        }
    }

    #[test]
    fn random_commits_match_a_map() {
        let mut random: Random = Random::new(11);
        let mut tree: Tree = Tree::default();
        let mut model: Model = Model::default();
        let mut pins: Vec<(u64, Model)> = Vec::default();
        for version in 1..=400 {
            let (ranges, keys): (Vec<KeyRange>, KeyWrites) = random_commit(&mut random, &model);
            apply_to_model(&mut model, version, &ranges, &keys);
            tree.apply(version, ranges, keys);
            random_pins(&mut random, &tree, &model, &mut pins);
            if version % 20 == 0 {
                check(&tree, &model, version);
                check_ranges(&mut random, &tree, &model);
                for (pinned, model) in &pins {
                    check(&tree, model, *pinned);
                }
            }
        }
        assert!(model.len() > 1000, "keys: {}", model.len());
        assert!(audit(&tree, tree.root, None, None) >= 3);
        for (version, _) in pins {
            tree.unpin(version);
        }
        tree.apply(401, Vec::default(), KeyWrites::default());
        assert_eq!(versions(&tree), model.len());
    }

    /// Makes the key of the `number`.
    fn key(number: u64) -> Vec<u8> {
        number.to_be_bytes().to_vec()
    }

    /// Makes a tree with the values of the `keys` at version one. Each value has 100 bytes.
    fn tree_of(keys: impl Iterator<Item = u64>) -> (Tree, Model) {
        let values: BTreeMap<Vec<u8>, Vec<u8>> =
            keys.map(|number| (key(number), vec![7; 100])).collect();
        let model: Model = values
            .iter()
            .map(|(key, value)| (key.clone(), (1, value.clone())))
            .collect();
        (Tree::new(1, values), model)
    }

    #[test]
    fn ranges_from_each_bound() {
        let (tree, model): (Tree, Model) = tree_of((0..2000).map(|number| number * 2));
        assert_eq!(audit(&tree, tree.root, None, None), 2);
        let Ok(Page::Inner(root)) = tree.pages.page(tree.root) else {
            panic!("the root is a leaf");
        };
        let separators: &[Vec<u8>] = root.keys();
        let mut keys: Vec<Vec<u8>> = [0, 1, separators.len() / 2, separators.len() - 1]
            .map(|index| separators[index].clone())
            .to_vec();
        keys.extend([
            key(0),
            key(1),
            key(100),
            key(101),
            key(3998),
            key(3999),
            key(9000),
        ]);
        let bounds: Vec<Bound<&[u8]>> = keys
            .iter()
            .flat_map(|key| {
                [
                    Bound::Included(key.as_slice()),
                    Bound::Excluded(key.as_slice()),
                ]
            })
            .chain([Bound::Unbounded])
            .collect();
        for start in &bounds {
            for end in &bounds {
                if Bounds::is_empty(*start, *end) {
                    continue;
                }
                for direction in [Direction::Forward, Direction::Reverse] {
                    let expected: Vec<Entry> = model_range(&model, *start, *end, direction);
                    let bounds: (Bound<&[u8]>, Bound<&[u8]>) = (*start, *end);
                    let entries: Vec<Entry> =
                        tree_range(&tree, &MemoryFile::new(), bounds, direction, 1);
                    assert_eq!(entries, expected, "{start:?}..{end:?}, {direction:?}");
                }
            }
        }
    }

    /// Gets the leaves under the page with the `id`, in key order.
    fn leaves(tree: &Tree, id: PageId) -> Vec<&LeafPage> {
        match tree.pages.page(id).unwrap() {
            Page::Leaf(leaf) => vec![leaf],
            Page::Inner(inner) => {
                let children = inner.children().iter();
                children.flat_map(|child| leaves(tree, *child)).collect()
            }
        }
    }

    /// Makes the writes that set the keys of the `numbers`. Each value has 100 bytes.
    fn sets(numbers: impl Iterator<Item = u64>) -> KeyWrites {
        numbers
            .map(|number| (key(number), Some(vec![7; 100])))
            .collect()
    }

    #[test]
    fn keys_written_in_order_fill_their_leaves() {
        for per_commit in [1, 7, 1000] {
            let mut tree: Tree = Tree::default();
            for (version, first) in (0..1000).step_by(per_commit).enumerate() {
                let keys: KeyWrites = sets(first..(first + per_commit as u64).min(1000));
                tree.apply(version as u64 + 1, Vec::default(), keys);
            }
            assert!(audit(&tree, tree.root, None, None) >= 2);
            let leaves: Vec<&LeafPage> = leaves(&tree, tree.root);
            let entry: usize = leaves[0].entries()[0].encoded_len();
            for (index, leaf) in leaves[..leaves.len() - 1].iter().enumerate() {
                let len: usize = leaf.encoded_len();
                assert!(
                    len + entry > Page::MAX_LEN,
                    "per commit: {per_commit}, leaf: {index}, len: {len}"
                );
            }
        }
    }

    #[test]
    fn keys_written_in_order_between_others_fill_their_leaves() {
        let (mut tree, mut model): (Tree, Model) = tree_of((0..500).chain(9000..9500));
        for number in 1000..3000 {
            let version: u64 = number - 998;
            let keys: KeyWrites = sets(number..number + 1);
            apply_to_model(&mut model, version, &[], &keys);
            tree.apply(version, Vec::default(), keys);
        }
        check(&tree, &model, 2001);
        let leaves: Vec<&LeafPage> = leaves(&tree, tree.root);
        let entry: usize = leaves[0].entries()[0].encoded_len();
        let per_leaf: usize = (Page::MAX_LEN - Page::HEADER_LEN) / entry;
        let fewest: usize = model.len().div_ceil(per_leaf);
        assert!(
            leaves.len() * 10 <= fewest * 11,
            "leaves: {}, fewest: {fewest}",
            leaves.len()
        );
    }

    #[test]
    fn keys_written_in_reverse_order_fill_their_leaves() {
        for per_commit in [1, 7] {
            let mut tree: Tree = Tree::default();
            for (version, last) in (0..1000_u64).rev().step_by(per_commit).enumerate() {
                let keys: KeyWrites = sets(last.saturating_sub(per_commit as u64 - 1)..last + 1);
                tree.apply(version as u64 + 1, Vec::default(), keys);
            }
            assert!(audit(&tree, tree.root, None, None) >= 2);
            let leaves: Vec<&LeafPage> = leaves(&tree, tree.root);
            let entry: usize = leaves[0].entries()[0].encoded_len();
            for (index, leaf) in leaves.iter().enumerate().skip(1) {
                let len: usize = leaf.encoded_len();
                assert!(
                    len + per_commit * entry > Page::MAX_LEN,
                    "per commit: {per_commit}, leaf: {index}, len: {len}"
                );
            }
        }
    }

    #[test]
    fn keys_written_in_an_order_fill_their_leaves_when_keys_before_are_written_again() {
        for is_rising in [true, false] {
            let number = |step: u64| if is_rising { step } else { 999 - step };
            let mut tree: Tree = Tree::default();
            let mut version: u64 = 0;
            for step in 0..1000_u64 {
                for written in [step, step.saturating_sub(1), step.saturating_sub(5)] {
                    version += 1;
                    let keys: KeyWrites = sets(number(written)..number(written) + 1);
                    tree.apply(version, Vec::default(), keys);
                }
            }
            let leaves: Vec<&LeafPage> = leaves(&tree, tree.root);
            let entry: usize = leaves[0].entries()[0].encoded_len();
            let per_leaf: usize = (Page::MAX_LEN - Page::HEADER_LEN) / entry;
            let fewest: usize = 1000_usize.div_ceil(per_leaf);
            assert!(
                leaves.len() * 10 <= fewest * 11,
                "is rising: {is_rising}, leaves: {}, fewest: {fewest}",
                leaves.len()
            );
        }
    }

    #[test]
    fn keys_written_in_reverse_order_between_others_fill_their_leaves() {
        let (mut tree, mut model): (Tree, Model) = tree_of((0..500).chain(9000..9500));
        for (version, number) in (2..).zip((1000..3000).rev()) {
            let keys: KeyWrites = sets(number..number + 1);
            apply_to_model(&mut model, version, &[], &keys);
            tree.apply(version, Vec::default(), keys);
        }
        check(&tree, &model, 2001);
        let leaves: Vec<&LeafPage> = leaves(&tree, tree.root);
        let entry: usize = leaves[0].entries()[0].encoded_len();
        let per_leaf: usize = (Page::MAX_LEN - Page::HEADER_LEN) / entry;
        let fewest: usize = model.len().div_ceil(per_leaf);
        assert!(
            leaves.len() * 10 <= fewest * 11,
            "leaves: {}, fewest: {fewest}",
            leaves.len()
        );
    }

    #[test]
    fn deleting_every_key_leaves_one_page() {
        let (mut tree, mut model): (Tree, Model) = tree_of(0..3000);
        assert!(audit(&tree, tree.root, None, None) >= 2);
        let mut random: Random = Random::new(5);
        for version in 2.. {
            let mut keys: KeyWrites = KeyWrites::default();
            for _ in 0..100 {
                if let Some(key) = model_key(&mut random, &model) {
                    keys.insert(key, None);
                }
            }
            if keys.is_empty() {
                break;
            }
            apply_to_model(&mut model, version, &[], &keys);
            tree.apply(version, Vec::default(), keys);
            check(&tree, &model, version);
        }
        assert_eq!(tree.pages.len(), 1);
        assert!(tree.pages.page(tree.root).unwrap().is_leaf());
    }

    #[test]
    fn delete_range_merges_pages() {
        let (mut tree, mut model): (Tree, Model) = tree_of(0..3000);
        let pages: usize = tree.pages.len();
        let ranges: Vec<KeyRange> = vec![(Bound::Included(key(100)), Bound::Excluded(key(2900)))];
        apply_to_model(&mut model, 2, &ranges, &KeyWrites::default());
        tree.apply(2, ranges, KeyWrites::default());
        check(&tree, &model, 2);
        assert_eq!(model.len(), 200);
        assert!(
            tree.pages.len() * 10 < pages,
            "pages: {}, before: {pages}",
            tree.pages.len()
        );
    }

    /// Makes a commit that deletes the keys below half the `number`, and sets the rest below it.
    fn delete_half(number: u64) -> (Vec<KeyRange>, KeyWrites) {
        let half: u64 = number / 2;
        let ranges: Vec<KeyRange> = vec![(Bound::Unbounded, Bound::Excluded(key(half)))];
        let keys: KeyWrites = (half..number)
            .map(|at| (key(at), Some(vec![8; 100])))
            .collect();
        (ranges, keys)
    }

    #[test]
    fn old_values_last_while_pinned() {
        let (mut tree, model): (Tree, Model) = tree_of(0..1000);
        let pinned: [u64; 2] = [tree.pin(), tree.pin()];
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = delete_half(1000);
        tree.apply(2, ranges, keys);
        check(&tree, &model, 1);
        assert_eq!(versions(&tree), 2000);
        tree.unpin(pinned[0]);
        tree.apply(3, Vec::default(), KeyWrites::default());
        check(&tree, &model, 1);
        tree.unpin(pinned[1]);
        assert_eq!(versions(&tree), 2000);
        tree.apply(4, Vec::default(), KeyWrites::default());
        assert_eq!(versions(&tree), 500);
        assert_eq!(leaf_entries(&tree, tree.root).len(), 500);
    }

    #[test]
    fn old_values_go_without_pins() {
        let (mut tree, _): (Tree, Model) = tree_of(0..1000);
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = delete_half(1000);
        tree.apply(2, ranges, keys);
        assert_eq!(versions(&tree), 500);
        assert_eq!(tree.stale.len(), 0);
    }

    /// A file in memory for the checkpoints of a tree, with no header or log.
    #[derive(Debug)]
    struct TestFile {
        file: MemoryFile,
        allocator: BlockAllocator,

        /// The last saved checkpoint, with the entries it has.
        saved: Option<(Saved, Model)>,

        /// The checkpoint being written, with the entries it has.
        pending: Option<(TreeImage, Model)>,
    }

    /// A checkpoint of a [TestFile] as the first blocks of its root and map, and its version.
    #[derive(Copy, Clone, Debug)]
    struct Saved {
        root: BlockId,
        map: BlockId,
        version: u64,
    }

    impl TestFile {
        /// Creates the [TestFile] with the places of a header.
        fn new() -> Self {
            Self {
                file: MemoryFile::new(),
                allocator: BlockAllocator::new(StoreHeader::END),
                saved: None,
                pending: None,
            }
        }

        /// Starts a checkpoint of the `tree`, which has the entries of the `model`.
        ///
        /// # Panics
        /// - If a checkpoint is pending.
        fn start(&mut self, tree: &Tree, model: &Model) {
            assert!(self.pending.is_none());
            let mut image: TreeImage = tree.image(|count| self.allocator.alloc_run(count));
            let freed = image
                .freed()
                .iter()
                .map(|block| block.index()..block.index() + 1);
            let map: MapImage = self.allocator.map_image(freed);
            image.add_map(map);
            self.pending = Some((image, model.clone()));
        }

        /// Writes the pending checkpoint, then saves it in the `tree` and frees what it gives.
        fn finish(&mut self, tree: &mut Tree) {
            if let Some(image) = self.write_pending() {
                let free: Vec<BlockId> = tree.save(image);
                self.free(free);
            }
        }

        /// Finishes the pending checkpoint as [TestFile::finish] does, saving the pages in parts.
        ///
        /// # Note
        /// - Between two parts, a random commit changes the `tree` and the `model`.
        fn finish_in_parts(&mut self, tree: &mut Tree, model: &mut Model, random: &mut Random) {
            let Some(image) = self.write_pending() else {
                return;
            };
            let mut save: ImageSave = ImageSave::new(image);
            tree.start_save(&mut save);
            while !save.is_done() {
                tree.save_pages(&mut save, 1 + random.next_below(4));
                audit(tree, tree.root, None, None);
                let version: u64 = tree.version + 1;
                let (ranges, keys): (Vec<KeyRange>, KeyWrites) = random_commit(random, model);
                apply_to_model(model, version, &ranges, &keys);
                tree.apply(version, ranges, keys);
            }
            let free: Vec<BlockId> = tree.end_save(save);
            self.free(free);
        }

        /// Writes the pending checkpoint and makes it the saved one, if one is pending.
        fn write_pending(&mut self) -> Option<TreeImage> {
            let (image, model): (TreeImage, Model) = self.pending.take()?;
            block_on(image.write(&self.file)).unwrap();
            self.check();
            let saved: Saved = Saved {
                root: image.root(),
                map: image.map(),
                version: image.version(),
            };
            self.saved = Some((saved, model));
            Some(image)
        }

        /// Frees the `blocks` that a save gave, then saves the map.
        fn free(&mut self, blocks: Vec<BlockId>) {
            for block in blocks {
                self.allocator.free_run(block.index()..block.index() + 1);
            }
            self.allocator.save_map();
            self.check();
        }

        /// Writes the pending checkpoint, then fails it.
        fn fail(&mut self, tree: &mut Tree) {
            if let Some((image, _)) = self.pending.take() {
                block_on(image.write(&self.file)).unwrap();
                tree.retire(image.blocks());
            }
        }

        /// Checks that the last saved checkpoint reads back, and its map has each block it doesn't.
        fn check(&self) {
            if let Some((saved, model)) = &self.saved {
                let read: Tree = read_tree(&self.file, saved.root, saved.version);
                check_in(&read, &self.file, model, saved.version);
                check_map(&self.file, &read, saved.map);
            }
        }

        /// Checks that each block is free, or held by the `tree`, the map or a pending checkpoint.
        fn check_blocks(&self, tree: &Tree) {
            let mut blocks: Vec<BlockId> = tree.held_blocks();
            blocks.extend(self.allocator.map().blocks());
            blocks.extend(self.pending.iter().flat_map(|(image, _)| image.blocks()));
            let free = self
                .allocator
                .free()
                .into_iter()
                .flat_map(|(start, end)| start..end);
            blocks.extend(free.map(BlockId::new));
            blocks.sort();
            let all: Vec<BlockId> = (StoreHeader::END..self.allocator.len())
                .map(BlockId::new)
                .collect();
            assert_eq!(blocks, all);
        }
    }

    /// Reads the tree of the `file` from the first block of its `root` page, as of the `version`.
    fn read_tree(file: &MemoryFile, root: BlockId, version: u64) -> Tree {
        block_on(Tree::read_all(file, root, version)).unwrap()
    }

    /// Checks that the map of the `file` from its `first` block has each block the `tree` doesn't.
    fn check_map(file: &MemoryFile, tree: &Tree, first: BlockId) {
        let map: FreeMap = block_on(FreeMap::read(file, first)).unwrap();
        map.assert_partition(tree.held_blocks());
    }

    /// Gets the number of pages and large values of the pending checkpoint of the `file`.
    fn pending_len(file: &TestFile) -> Option<(usize, usize)> {
        let pending: Option<&(TreeImage, Model)> = file.pending.as_ref();
        pending.map(|(image, _)| (image.pages().len(), image.values().len()))
    }

    #[test]
    fn checkpoints_read_back() {
        let mut random: Random = Random::new(23);
        let mut tree: Tree = Tree::default();
        let mut model: Model = Model::default();
        let mut file: TestFile = TestFile::new();
        for version in 1..=300 {
            let (ranges, keys): (Vec<KeyRange>, KeyWrites) = random_commit(&mut random, &model);
            apply_to_model(&mut model, version, &ranges, &keys);
            tree.apply(version, ranges, keys);
            match random.next_below(6) {
                0 if file.pending.is_none() => file.start(&tree, &model),
                1 => file.finish(&mut tree),
                2 => file.fail(&mut tree),
                _ => {}
            }
            if version % 20 == 0 {
                check_in(&tree, &file.file, &model, version);
                file.check_blocks(&tree);
            }
        }
        file.finish(&mut tree);
        file.start(&tree, &model);
        file.finish(&mut tree);
        assert_eq!(tree.pages.retired().len(), 0);
        assert!(audit(&tree, tree.root, None, None) >= 3);
        let entries: Vec<&LeafEntry> = leaf_entries(&tree, tree.root);
        assert!(entries.iter().any(|entry| entry.runs().count() > 0));
        assert_eq!(
            tree.image(|count| file.allocator.alloc_run(count))
                .pages()
                .len(),
            0
        );
    }

    #[test]
    fn commits_between_the_parts_of_a_save_are_in_the_next_checkpoint() {
        let mut random: Random = Random::new(29);
        let (mut tree, mut model): (Tree, Model) = tree_of(0..5000);
        let mut file: TestFile = TestFile::new();
        for round in 0..6 {
            file.start(&tree, &model);
            let pages: usize = pending_len(&file).map_or(0, |(pages, _)| pages);
            assert!(pages > 4, "round: {round}, pages: {pages}");
            file.finish_in_parts(&mut tree, &mut model, &mut random);
            file.check_blocks(&tree);
        }
        file.start(&tree, &model);
        file.finish(&mut tree);
        file.check_blocks(&tree);
    }

    #[test]
    fn early_images_of_a_few_pages_each_bring_the_tree_within_its_cache() {
        let (mut tree, model): (Tree, Model) = tree_of(0..5000);
        let mut file: TestFile = TestFile::new();
        let cache: usize = tree.memory_len() / 2;
        tree.set_cache_bytes(cache);
        let most: usize = 4 * Page::MAX_LEN;
        let images: usize = tree.early_images(most);
        assert!(images > 4, "images: {images}");
        for part in 0..images {
            let image: TreeImage = tree
                .early_image(most, |count| file.allocator.alloc_run(count))
                .unwrap();
            let bytes: usize = image.pages().iter().map(|page| page.bytes.len()).sum();
            assert!(
                bytes > 0 && bytes <= most + Page::MAX_LEN,
                "part: {part}, bytes: {bytes}"
            );
            block_on(image.write_pages(&file.file)).unwrap();
            tree.save_early(image);
        }
        assert!(tree.memory_len() <= cache && tree.early_images(most) == 0);
        tree.set_cache_bytes(usize::MAX);
        load_range(&mut tree, &file.file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 1);
    }

    #[test]
    fn one_change_writes_its_path() {
        let (mut tree, mut model): (Tree, Model) = tree_of(0..10_000);
        assert_eq!(audit(&tree, tree.root, None, None), 3);
        let mut file: TestFile = TestFile::new();
        file.start(&tree, &model);
        file.finish(&mut tree);
        let keys: KeyWrites = [(key(5000), Some(vec![9; 100]))].into_iter().collect();
        apply_to_model(&mut model, 2, &[], &keys);
        tree.apply(2, Vec::default(), keys);
        file.start(&tree, &model);
        assert_eq!(pending_len(&file), Some((3, 0)));
        let held: usize = tree.held_blocks().len();
        file.finish(&mut tree);
        assert_eq!(tree.held_blocks().len(), held);
        file.check_blocks(&tree);
    }

    #[test]
    fn pages_removed_during_a_checkpoint_last_until_the_next() {
        let (mut tree, mut model): (Tree, Model) = tree_of(0..3000);
        let mut file: TestFile = TestFile::new();
        file.start(&tree, &model);
        file.finish(&mut tree);
        let keys: KeyWrites = [(key(0), Some(vec![9; 100]))].into_iter().collect();
        apply_to_model(&mut model, 2, &[], &keys);
        tree.apply(2, Vec::default(), keys);
        file.start(&tree, &model);
        let pages: usize = tree.pages.len();
        let ranges: Vec<KeyRange> = vec![(Bound::Included(key(100)), Bound::Excluded(key(2900)))];
        apply_to_model(&mut model, 3, &ranges, &KeyWrites::default());
        tree.apply(3, ranges, KeyWrites::default());
        assert!(tree.pages.len() * 10 < pages, "pages: {}", tree.pages.len());
        file.finish(&mut tree);
        assert!(!tree.pages.retired().is_empty());
        file.start(&tree, &model);
        file.finish(&mut tree);
        assert_eq!(tree.pages.retired().len(), 0);
        file.check_blocks(&tree);
    }

    /// Sets the `key` to the `value` in the `tree` and the `model`, in a commit with the `version`.
    fn set(tree: &mut Tree, model: &mut Model, version: u64, key: Vec<u8>, value: Vec<u8>) {
        let keys: KeyWrites = [(key, Some(value))].into_iter().collect();
        apply_to_model(model, version, &[], &keys);
        tree.apply(version, Vec::default(), keys);
    }

    #[test]
    fn a_small_change_keeps_the_large_value() {
        let (mut tree, mut model): (Tree, Model) = tree_of(0..20);
        set(&mut tree, &mut model, 2, key(5), vec![7; 20_000]);
        let mut file: TestFile = TestFile::new();
        file.start(&tree, &model);
        assert_eq!(pending_len(&file), Some((1, 1)));
        file.finish(&mut tree);
        set(&mut tree, &mut model, 3, key(6), vec![2; 10]);
        file.start(&tree, &model);
        assert_eq!(pending_len(&file), Some((1, 0)));
        file.finish(&mut tree);
        set(&mut tree, &mut model, 4, key(5), vec![8; 20_000]);
        file.start(&tree, &model);
        assert_eq!(pending_len(&file), Some((1, 1)));
        file.finish(&mut tree);
        // The root and the value's run.
        assert_eq!(tree.held_blocks().len(), 1 + 5);
        file.check_blocks(&tree);
    }

    #[test]
    fn a_value_dropped_during_a_checkpoint_lasts_until_the_next() {
        let (mut tree, mut model): (Tree, Model) = tree_of(0..20);
        set(&mut tree, &mut model, 2, key(5), vec![7; 20_000]);
        let mut file: TestFile = TestFile::new();
        file.start(&tree, &model);
        set(&mut tree, &mut model, 3, key(5), vec![1; 10]);
        file.finish(&mut tree);
        assert_eq!(tree.pages.retired().len(), 5);
        file.check_blocks(&tree);
        file.start(&tree, &model);
        file.finish(&mut tree);
        assert_eq!(tree.pages.retired().len(), 0);
        file.check_blocks(&tree);
    }

    #[test]
    fn read_drops_old_values_at_the_next_commit() {
        let (mut tree, model): (Tree, Model) = tree_of(0..1000);
        let pinned: u64 = tree.pin();
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = delete_half(1000);
        tree.apply(2, ranges, keys);
        let mut file: TestFile = TestFile::new();
        file.start(&tree, &model);
        let Some((image, _)) = &file.pending else {
            panic!("no checkpoint");
        };
        block_on(image.write(&file.file)).unwrap();
        let mut read: Tree = read_tree(&file.file, image.root(), 2);
        check_in(&read, &file.file, &model, 1);
        assert_eq!(versions(&read), 2000);
        read.apply(3, Vec::default(), KeyWrites::default());
        assert_eq!(versions(&read), 500);
        tree.unpin(pinned);
    }

    /// Gives a run for a large value, which the test has none of.
    fn no_run(_: &[u8], _: u64, _: &[u8]) -> ValueRun {
        panic!("a large value");
    }

    /// Encodes an inner page with one key, whose children are the blocks with the `children`.
    fn inner_bytes(children: [u64; 2]) -> Vec<u8> {
        let mut inner: InnerPage = InnerPage::new(PageId::new(0), 1);
        inner.insert(0, vec![(b"m".to_vec(), PageId::new(1))]);
        Page::Inner(inner).encode(&children.map(BlockId::new), &mut no_run)
    }

    #[test]
    fn read_a_broken_tree() {
        let leaf: Vec<u8> = Page::default().encode(&[], &mut no_run);
        let mut high_version_leaf: LeafPage = LeafPage::default();
        assert!(high_version_leaf.write(b"a", 2, Some(b"1".to_vec()), 0, &mut Vec::default()));
        let high_version: Vec<u8> = Page::Leaf(high_version_leaf).encode(&[], &mut no_run);
        let mut out_of_bounds_leaf: LeafPage = LeafPage::default();
        assert!(out_of_bounds_leaf.write(b"z", 1, Some(b"1".to_vec()), 0, &mut Vec::default()));
        let out_of_bounds: Vec<u8> = Page::Leaf(out_of_bounds_leaf).encode(&[], &mut no_run);
        let test_cases: &[(&str, &[Vec<u8>])] = &[
            (
                "a root that names itself",
                &[inner_bytes([2, 3]), leaf.clone()],
            ),
            ("duplicate children", &[inner_bytes([3, 3]), leaf.clone()]),
            (
                "leaves at two depths",
                &[inner_bytes([3, 4]), leaf.clone(), inner_bytes([5, 6])],
            ),
            ("leaf version above tree version", &[high_version]),
            (
                "leaf key outside parent bounds",
                &[inner_bytes([3, 4]), out_of_bounds, leaf.clone()],
            ),
            ("not a page", &[b"not a page".to_vec()]),
        ];
        for (name, pages) in test_cases {
            let file: MemoryFile = MemoryFile::new();
            for (index, bytes) in (StoreHeader::END..).zip(pages.iter()) {
                let blocks: [BlockId; 1] = [BlockId::new(index)];
                block_on(BlockChain::write(&file, &blocks, bytes)).unwrap();
            }
            let root: BlockId = BlockId::new(StoreHeader::END);
            let read: Result<Tree, Error> = block_on(Tree::read_all(&file, root, 1));
            assert_eq!(read.err(), Some(Error::Corrupt), "case: {name}");
        }
        let file: MemoryFile = MemoryFile::new();
        let root: BlockId = BlockId::new(StoreHeader::END);
        block_on(BlockChain::write(&file, &[root], &leaf)).unwrap();
        assert!(block_on(Tree::read_all(&file, root, 1)).is_ok());
        block_on(BlockChain::write(&file, &[BlockId::new(0)], &leaf)).unwrap();
        assert_eq!(
            block_on(Tree::read_all(&file, BlockId::new(0), 1)).err(),
            Some(Error::Corrupt)
        );
    }

    /// Writes the `tree`, which has the entries of the `model`, then reads its root back.
    ///
    /// # Note
    /// - It gives the tree that was read, whose other pages are yet to be read, and the file.
    fn written(tree: Tree, model: &Model) -> (Tree, MemoryFile) {
        let (tree, file): (Tree, TestFile) = written_to(tree, model);
        (tree, file.file)
    }

    /// Writes the `tree` and reads its root back as [written] does, for more checkpoints.
    ///
    /// # Note
    /// - It gives the tree that was read, and the file with the checkpoint it was read from.
    fn written_to(mut tree: Tree, model: &Model) -> (Tree, TestFile) {
        let mut file: TestFile = TestFile::new();
        file.start(&tree, model);
        file.finish(&mut tree);
        let Some((saved, _)) = &file.saved else {
            panic!("no checkpoint");
        };
        let read = Tree::read(&file.file, saved.root, saved.version);
        (block_on(read).unwrap(), file)
    }

    /// Writes a checkpoint of the `tree`, which has the entries of the `model`, to the `file`.
    ///
    /// # Note
    /// - The checkpoint is read back and checked. See [TestFile::check].
    fn checkpoint(file: &mut TestFile, tree: &mut Tree, model: &Model) {
        file.start(tree, model);
        file.finish(tree);
    }

    /// Reads the `missing` page of the `tree` from the `file`, and adds it.
    fn load(tree: &mut Tree, file: &MemoryFile, missing: MissingPage) {
        let loaded: LoadedPage = block_on(Tree::load_page(file, missing)).unwrap();
        tree.add_loaded(loaded).unwrap();
    }

    /// Reads every page of the `tree` from the `file` that a forward range of it needs.
    fn load_range(tree: &mut Tree, file: &MemoryFile, start: Bound<&[u8]>, end: Bound<&[u8]>) {
        loop {
            let entries = tree.range(start, end, Direction::Forward);
            let Some(missing) = entries.into_iter().find_map(Result::err) else {
                return;
            };
            load(tree, file, missing);
        }
    }

    #[test]
    fn reads_stop_at_pages_yet_to_be_read() {
        let (tree, model): (Tree, Model) = tree_of(0..3000);
        let (mut tree, file): (Tree, MemoryFile) = written(tree, &model);
        let level: u8 = tree.pages.level(tree.root);
        assert!(level >= 1, "level: {level}");
        let mut reads: u8 = 0;
        while let Err(missing) = tree.get(&key(1500)) {
            assert_eq!(missing.level, level - 1 - reads);
            load(&mut tree, &file, missing);
            reads += 1;
        }
        assert_eq!(reads, level);
        let found: Option<IndexEntry<ValueRun>> = tree.get(&key(1500)).unwrap();
        let value: IndexValue<ValueRun> = IndexValue::Bytes(&[7; 100]);
        assert_eq!(found.map(|found| found.value), Some(value));
        let entries = tree.range(Bound::Unbounded, Bound::Unbounded, Direction::Forward);
        let entries: Vec<Committed<ValueRun, MissingPage>> = entries.collect();
        assert!(matches!(entries.as_slice(), [Err(_)]));
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 1);
    }

    /// A range as its direction and bounds, and whether it stops at a page yet to be read.
    type RangeStop<'a> = (Direction, Bound<&'a [u8]>, Bound<&'a [u8]>, bool);

    /// Writes a tree of two levels with the values of the keys below 1000, and reads its root.
    ///
    /// # Note
    /// - It gives the tree, its model, its file, and the keys of the root.
    fn two_levels() -> (Tree, Model, TestFile, Vec<Vec<u8>>) {
        let (tree, model): (Tree, Model) = tree_of(0..1000);
        let (tree, file): (Tree, TestFile) = written_to(tree, &model);
        let Ok(Page::Inner(root)) = tree.pages.page(tree.root) else {
            panic!("the root is a leaf");
        };
        assert_eq!(root.level(), 1);
        let keys: Vec<Vec<u8>> = root.keys().to_vec();
        (tree, model, file, keys)
    }

    #[test]
    fn ranges_dont_read_pages_past_their_end() {
        let (mut tree, model, file, keys): (Tree, Model, TestFile, Vec<Vec<u8>>) = two_levels();
        let file: MemoryFile = file.file;
        let (first, last): (&[u8], &[u8]) = (&keys[0], &keys[keys.len() - 1]);
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Excluded(first));
        load_range(&mut tree, &file, Bound::Included(last), Bound::Unbounded);
        let below = (Bound::Unbounded, Bound::Excluded(last));
        let below_last: &[u8] = model.range::<[u8], _>(below).next_back().unwrap().0;
        let test_cases: &[RangeStop] = &[
            (
                Direction::Forward,
                Bound::Unbounded,
                Bound::Excluded(first),
                false,
            ),
            (
                Direction::Forward,
                Bound::Unbounded,
                Bound::Included(first),
                true,
            ),
            (
                Direction::Reverse,
                Bound::Included(last),
                Bound::Unbounded,
                false,
            ),
            (
                Direction::Reverse,
                Bound::Excluded(last),
                Bound::Unbounded,
                false,
            ),
            (
                Direction::Reverse,
                Bound::Included(below_last),
                Bound::Unbounded,
                true,
            ),
        ];
        for (direction, start, end, stops) in test_cases {
            let mut entries = tree.range(*start, *end, *direction);
            let stopped: bool = entries.any(|found| found.is_err());
            assert_eq!(stopped, *stops, "{start:?}..{end:?}, {direction:?}");
        }
    }

    /// Makes the key of the `number` after a long prefix, so few keys fit in a page.
    fn long_key(number: u64) -> Vec<u8> {
        [[9; 400].as_slice(), &number.to_be_bytes()].concat()
    }

    /// Writes a tree of three levels or more with the values of 1000 long keys, and reads its root.
    ///
    /// # Note
    /// - It gives the tree, its model and its file.
    fn three_levels() -> (Tree, Model, TestFile) {
        let values: BTreeMap<Vec<u8>, Vec<u8>> = (0..1000)
            .map(|number| (long_key(number), vec![7; 100]))
            .collect();
        let model: Model = values
            .iter()
            .map(|(key, value)| (key.clone(), (1, value.clone())))
            .collect();
        let (tree, file): (Tree, TestFile) = written_to(Tree::new(1, values), &model);
        assert!(tree.pages.level(tree.root) >= 2);
        (tree, model, file)
    }

    #[test]
    fn a_page_read_twice_is_added_once() {
        let (mut tree, model, file): (Tree, Model, TestFile) = three_levels();
        let file: MemoryFile = file.file;
        let Err(missing) = tree.get(&long_key(500)) else {
            panic!("the page was read");
        };
        assert!(missing.level >= 1);
        let first: LoadedPage = block_on(Tree::load_page(&file, missing)).unwrap();
        let second: LoadedPage = block_on(Tree::load_page(&file, missing)).unwrap();
        tree.add_loaded(first).unwrap();
        let pages: usize = tree.pages.len();
        assert!(!tree.pages.is_missing(&missing));
        tree.add_loaded(second).unwrap();
        assert_eq!(tree.pages.len(), pages);
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 1);
    }

    #[test]
    fn missing_names_the_pages_a_commit_needs() {
        let (tree, mut model): (Tree, Model) = tree_of(0..3000);
        let (mut tree, file): (Tree, MemoryFile) = written(tree, &model);
        let ranges: Vec<KeyRange> = vec![(Bound::Included(key(100)), Bound::Excluded(key(900)))];
        let keys: KeyWrites = [(key(2000), Some(vec![8; 10])), (key(2900), None)].into();
        let mut reads: usize = 0;
        while let Some(missing) = tree.missing(&ranges, keys.keys().map(Vec::as_slice)) {
            load(&mut tree, &file, missing);
            reads += 1;
        }
        assert!(reads > 2 && reads < tree.pages.len(), "reads: {reads}");
        apply_to_model(&mut model, 2, &ranges, &keys);
        tree.apply(2, ranges, keys);
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 2);
    }

    /// Gets the number of children of the inner page with the `id`.
    fn children(tree: &Tree, id: PageId) -> usize {
        match tree.pages.page(id) {
            Ok(Page::Inner(inner)) => inner.children().len(),
            _ => panic!("the page isn't an inner page in memory"),
        }
    }

    /// Reads each page that a commit without writes needs, and gives the levels of the pages.
    fn load_missing(tree: &mut Tree, file: &MemoryFile) -> Vec<u8> {
        let mut levels: Vec<u8> = Vec::default();
        while let Some(missing) = tree.missing(&[], std::iter::empty()) {
            levels.push(missing.level);
            load(tree, file, missing);
        }
        levels
    }

    /// Applies a commit that writes the `keys` to the `tree` and the `model`.
    fn apply(tree: &mut Tree, model: &mut Model, version: u64, keys: KeyWrites) {
        apply_to_model(model, version, &[], &keys);
        tree.apply(version, Vec::default(), keys);
    }

    #[test]
    fn a_page_that_shrinks_merges_once_a_commit_reads_its_sibling() {
        let (mut tree, mut model, mut file, separators): (Tree, Model, TestFile, Vec<Vec<u8>>) =
            two_levels();
        while let Err(missing) = tree.get(&key(0)) {
            load(&mut tree, &file.file, missing);
        }
        let first_leaf = (Bound::Unbounded, Bound::Excluded(separators[0].clone()));
        let deleted = model.range(first_leaf).map(|(key, _)| (key.clone(), None));
        let deleted: KeyWrites = deleted.collect();
        apply(&mut tree, &mut model, 2, deleted);
        assert_eq!(children(&tree, tree.root), separators.len() + 1);
        checkpoint(&mut file, &mut tree, &model);
        assert_eq!(load_missing(&mut tree, &file.file), [0]);
        apply(&mut tree, &mut model, 3, KeyWrites::default());
        assert_eq!(children(&tree, tree.root), separators.len());
        assert_eq!(load_missing(&mut tree, &file.file), []);
        checkpoint(&mut file, &mut tree, &model);
        load_range(&mut tree, &file.file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 3);
    }

    #[test]
    fn a_trim_drops_no_more_pages_than_it_needs() {
        let (mut tree, _, file, separators): (Tree, Model, TestFile, Vec<Vec<u8>>) = two_levels();
        let file: MemoryFile = file.file;
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Unbounded);
        let leaves = |tree: &Tree| -> usize {
            let Ok(Page::Inner(root)) = tree.pages.page(tree.root) else {
                panic!("the root isn't an inner page in memory");
            };
            let leaves = root.children().iter();
            leaves
                .filter(|leaf| tree.pages.page(**leaf).is_ok())
                .count()
        };
        let (len, count): (usize, usize) = (tree.memory_len(), separators.len() + 1);
        assert!(count > 16, "count: {count}");
        assert_eq!(leaves(&tree), count);
        tree.set_cache_bytes(len - 1);
        assert_eq!(leaves(&tree), count - 1);
        let dropped: usize = len - tree.memory_len();
        tree.set_cache_bytes(len - dropped - 1);
        assert_eq!(leaves(&tree), count - 2);
        assert!(tree.is_counted() && tree.is_placed());
    }

    #[test]
    fn a_page_that_grows_doesnt_wait_for_its_sibling() {
        let (mut tree, mut model, file, separators): (Tree, Model, TestFile, Vec<Vec<u8>>) =
            two_levels();
        let file: MemoryFile = file.file;
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Included(&key(0)));
        let first_leaf = (
            Bound::Excluded(key(0)),
            Bound::Excluded(separators[0].clone()),
        );
        let deleted = model.range(first_leaf).map(|(key, _)| (key.clone(), None));
        let deleted: KeyWrites = deleted.collect();
        apply(&mut tree, &mut model, 2, deleted);
        assert_eq!(load_missing(&mut tree, &file), [0]);
        apply(&mut tree, &mut model, 3, KeyWrites::default());
        assert_eq!(children(&tree, tree.root), separators.len() + 1);
        tree.set_cache_bytes(0);
        tree.set_cache_bytes(usize::MAX);
        apply(&mut tree, &mut model, 4, sets(1..2));
        assert_eq!(load_missing(&mut tree, &file), []);
        apply(&mut tree, &mut model, 5, [(key(1), None)].into());
        assert_eq!(load_missing(&mut tree, &file), [0]);
        load_range(&mut tree, &file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 5);
    }

    #[test]
    fn early_write_drops_cold_pages_instead_of_hot_ones() {
        let (mut tree, _, mut file, separators): (Tree, Model, TestFile, Vec<Vec<u8>>) =
            two_levels();
        load_range(&mut tree, &file.file, Bound::Unbounded, Bound::Unbounded);
        let Some(Page::Inner(root)) = tree.pages.peek(tree.root) else {
            panic!("the root isn't an inner page in memory");
        };
        let cold: PageId = root.children()[0];
        let others: Vec<PageId> = root.children()[2..].to_vec();
        // Dirty the first leaf, advance the clock on the second, then read the rest at the new time.
        tree.apply(2, Vec::default(), [(key(0), Some(vec![9; 100]))].into());
        tree.apply(
            3,
            Vec::default(),
            [(separators[0].clone(), Some(vec![8; 100]))].into(),
        );
        let hot_time: u64 = tree.pages.clock();
        for separator in &separators[1..] {
            assert!(tree.get(separator).unwrap().is_some());
        }
        tree.hold(hot_time);
        let target: usize = tree.memory_len() - 1;
        tree.set_cache_bytes(target);
        let image: TreeImage = tree
            .early_image(1, |count| file.allocator.alloc_run(count))
            .unwrap();
        assert_eq!(image.pages().len(), 1);
        assert_eq!(image.pages()[0].id, cold);
        tree.save_early(image);
        assert!(tree.pages.peek(cold).is_none());
        assert!(others.iter().all(|id| tree.pages.peek(*id).is_some()));
        tree.release(hot_time);
    }

    #[test]
    fn reloading_a_leaf_doesnt_duplicate_stale_keys() {
        let (mut tree, mut model, mut file, _): (Tree, Model, TestFile, Vec<Vec<u8>>) =
            two_levels();
        load_range(&mut tree, &file.file, Bound::Unbounded, Bound::Unbounded);
        let pin: u64 = tree.pin();
        apply(
            &mut tree,
            &mut model,
            2,
            [(key(0), Some(vec![9; 100]))].into(),
        );
        checkpoint(&mut file, &mut tree, &model);
        assert_eq!(tree.stale.len(), 1);
        for _ in 0..10 {
            tree.set_cache_bytes(0);
            tree.set_cache_bytes(usize::MAX);
            while let Err(missing) = tree.get(&key(0)) {
                load(&mut tree, &file.file, missing);
            }
        }
        assert_eq!(tree.stale.len(), 1);
        tree.unpin(pin);
        apply(&mut tree, &mut model, 3, KeyWrites::default());
        assert!(tree.stale.is_empty());
        assert!(tree.stale_keys.is_empty());
    }

    #[test]
    fn read_page_rejects_a_value_run_past_the_end_of_the_file() {
        let file: MemoryFile = MemoryFile::new();
        let leaf: LeafPage = {
            let mut leaf: LeafPage = LeafPage::default();
            let large: Vec<u8> = vec![5; LeafEntry::MAX_INLINE + 1];
            assert!(leaf.write(b"k", 1, Some(large), 1, &mut Vec::default()));
            leaf
        };
        // Encode the leaf with a ValueRun whose blocks extend past the file length.
        let bytes: Vec<u8> = Page::Leaf(leaf).encode(&[], &mut |_, _, _| {
            let mut raw: Vec<u8> = Vec::default();
            raw.extend_from_slice(&2u64.to_le_bytes());
            raw.extend_from_slice(&(1u64 << 40).to_le_bytes());
            raw.extend_from_slice(&0u32.to_le_bytes());
            ValueRun::decode(&mut raw.as_slice()).unwrap()
        });
        let block: BlockId = BlockId::new(2);
        block_on(BlockChain::write(&file, &[block], &bytes)).unwrap();
        let read: Result<Tree, Error> = block_on(Tree::read(&file, block, 1));
        assert_eq!(read.unwrap_err(), Error::Corrupt);
    }

    #[test]
    fn read_page_rejects_overlapping_value_runs() {
        let file: MemoryFile = MemoryFile::new();
        let large: Vec<u8> = vec![5; LeafEntry::MAX_INLINE + 1];
        let mut leaf: LeafPage = LeafPage::default();
        assert!(leaf.write(b"a", 1, Some(large.clone()), 1, &mut Vec::default()));
        assert!(leaf.write(b"b", 1, Some(large.clone()), 1, &mut Vec::default()));
        let run: ValueRun = ValueRun::new(BlockId::new(3), &large);
        block_on(run.write(&file, &large)).unwrap();
        let bytes: Vec<u8> = Page::Leaf(leaf).encode(&[], &mut |_, _, _| run);
        let root: BlockId = BlockId::new(2);
        block_on(BlockChain::write(&file, &[root], &bytes)).unwrap();
        assert_eq!(
            block_on(Tree::read(&file, root, 1)).err(),
            Some(Error::Corrupt)
        );

        // A single ValueRun overlapping the leaf's own block is also rejected.
        let mut single: LeafPage = LeafPage::default();
        assert!(single.write(b"a", 1, Some(large.clone()), 1, &mut Vec::default()));
        let self_run: ValueRun = ValueRun::new(root, &large);
        let bytes: Vec<u8> = Page::Leaf(single).encode(&[], &mut |_, _, _| self_run);
        block_on(BlockChain::write(&file, &[root], &bytes)).unwrap();
        assert_eq!(
            block_on(Tree::read(&file, root, 1)).err(),
            Some(Error::Corrupt)
        );
    }

    #[test]
    fn an_inner_page_that_shrinks_merges_once_a_commit_reads_its_sibling() {
        let (mut tree, mut model, mut file): (Tree, Model, TestFile) = three_levels();
        while let Err(missing) = tree.get(&long_key(0)) {
            load(&mut tree, &file.file, missing);
        }
        let (steps, _): (Vec<Step>, PageId) = tree.path_to(&long_key(0), 1).unwrap();
        let parent: PageId = steps[steps.len() - 1].page;
        let Ok(Page::Inner(inner)) = tree.pages.page(parent) else {
            panic!("the parent isn't an inner page in memory");
        };
        let (before, end): (usize, Vec<u8>) = (inner.children().len(), inner.keys()[0].clone());
        let ranges: Vec<KeyRange> = vec![(Bound::Unbounded, Bound::Excluded(end))];
        while let Some(missing) = tree.missing(&ranges, std::iter::empty()) {
            load(&mut tree, &file.file, missing);
        }
        apply_to_model(&mut model, 2, &ranges, &KeyWrites::default());
        tree.apply(2, ranges, KeyWrites::default());
        assert_eq!(children(&tree, parent), before);
        checkpoint(&mut file, &mut tree, &model);
        assert_eq!(load_missing(&mut tree, &file.file), [1]);
        apply(&mut tree, &mut model, 3, KeyWrites::default());
        assert_eq!(children(&tree, parent), before - 1);
        checkpoint(&mut file, &mut tree, &model);
        load_range(&mut tree, &file.file, Bound::Unbounded, Bound::Unbounded);
        check(&tree, &model, 3);
    }

    #[test]
    fn a_shrunk_leaf_merges_left_when_its_right_sibling_is_too_large() {
        let mut tree: Tree = Tree::default();
        let mut model: Model = Model::default();
        let mut keys: KeyWrites = KeyWrites::default();
        keys.insert(b"a".to_vec(), Some(vec![1; 10]));
        for i in 0u32..80 {
            keys.insert(format!("m{i:03}").into_bytes(), Some(vec![2; 60]));
        }
        let mut huge: Vec<u8> = vec![b'z'; Page::MAX_LEN];
        huge[0] = b'z';
        keys.insert(huge, Some(vec![3; 10]));
        apply(&mut tree, &mut model, 1, keys);
        let before: usize = children(&tree, tree.root);
        assert!(before >= 3, "children: {before}");
        let ranges: Vec<KeyRange> = vec![(
            Bound::Included(b"m".to_vec()),
            Bound::Excluded(b"n".to_vec()),
        )];
        apply_to_model(&mut model, 2, &ranges, &KeyWrites::default());
        tree.apply(2, ranges, KeyWrites::default());
        assert_eq!(children(&tree, tree.root), 2);
        check(&tree, &model, 2);
    }

    #[test]
    fn encoding_an_image_plan_allows_concurrent_commits() {
        use crate::IndexStore;

        let mut model: Model = Model::default();
        let store: IndexStore<Tree> = IndexStore::default();
        let mut keys: KeyWrites = KeyWrites::default();
        for i in 0u32..100 {
            keys.insert(format!("k{i:03}").into_bytes(), Some(vec![1; 80]));
        }
        apply(&mut store.write(), &mut model, 1, keys);
        let at_v1: Model = model.clone();

        let plan: ImagePlan = store.read().plan_image();
        let mut allocator: BlockAllocator = BlockAllocator::new(StoreHeader::END);
        let mut committed: bool = false;
        let image: TreeImage = plan.encode(|count| {
            if !committed {
                committed = true;
                let mut next: KeyWrites = KeyWrites::default();
                next.insert(b"k000".to_vec(), Some(vec![9; 80]));
                next.insert(b"k099".to_vec(), None);
                next.insert(b"k100".to_vec(), Some(vec![8; 80]));
                apply(&mut store.write(), &mut model, 2, next);
            }
            allocator.alloc_run(count)
        });
        assert!(committed);
        let file: MemoryFile = MemoryFile::new();
        block_on(image.write_pages(&file)).unwrap();
        let root: BlockId = image.root();
        let saved: Tree = block_on(Tree::read_all(&file, root, 1)).unwrap();
        check_in(&saved, &file, &at_v1, 1);
        let _ = store.write().save(image);
        check(&store.read(), &model, 2);
    }

    #[test]
    fn held_uses_drop_does_not_trim_when_holds_lock_is_poisoned() {
        use crate::{HeldUses, IndexStore};

        let store: IndexStore<Tree> = IndexStore::default();
        store.write().set_cache_bytes(0);
        let held: HeldUses<'_, Tree> = HeldUses::new(&store, 0);
        store.read().pages.poison_holds();
        assert!(!store.read().release(0));
        drop(held);
    }
}
