use crate::disk::{
    BlockChain, BlockFile, BlockId, InnerPage, LeafPage, Page, PageId, PageImage, PageTable,
    TreeImage, TreeRange, ValueImage, ValueRun,
};
use crate::{Direction, Error, Index, IndexEntry, KeyRange, KeyWrites};
use std::collections::{BTreeMap, VecDeque};
use std::mem;
use std::ops::Bound;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// A B+tree of the committed entries of a store.
///
/// # Note
/// - Its leaves hold the entries in key order. Its inner pages lead each key to one leaf.
/// - Every leaf is at the same depth.
/// - A page that grows too large for a block splits into pages of about the same length.
/// - A page that shrinks to a quarter of a block merges with a sibling, if the two fit in one.
/// - It keeps the old values that a read as of a pinned version can see.
/// - Once the last pin of a version is gone, the next commit drops the values only it could see.
/// - A checkpoint writes the pages that changed since the last one. See [Tree::image].
/// - A large value has a run of blocks of its own, which later checkpoints reuse.
#[derive(Debug)]
pub(crate) struct Tree {
    version: u64,
    root: PageId,
    pages: PageTable,

    /// The number of pins of each pinned version.
    pins: Mutex<BTreeMap<u64, usize>>,

    /// The keys with old values kept for pins, each with the version that wrote over them.
    stale: VecDeque<(u64, Vec<u8>)>,

    /// The blocks of the map of the free blocks of the checkpoint that the tree was last saved in.
    map: Vec<BlockId>,
}

/// A step down a [Tree], as an inner page and the index of the child it goes to.
#[derive(Copy, Clone, Debug)]
struct Step {
    page: PageId,
    index: usize,
}

/// A page read from a file, with the first block of each of its children, and its own blocks.
type ReadPage = (Page, Vec<BlockId>, Vec<BlockId>);

/// A page of a [Tree] in a file that is yet to be read.
#[derive(Copy, Clone, Debug)]
struct Unread {
    /// The page's first block.
    block: BlockId,

    /// The page above it, unless it's the root.
    parent: Option<PageId>,

    /// The number of pages above it.
    depth: usize,
}

impl Tree {
    //! Constants

    /// The most pages above a page of a tree in a file. A file can't hold a tree that deep.
    const MAX_DEPTH: usize = 64;
}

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
            pins: Mutex::default(),
            stale: VecDeque::default(),
            map: Vec::default(),
        }
    }
}

impl Default for Tree {
    fn default() -> Self {
        Self::new(0, BTreeMap::default())
    }
}

impl Tree {
    //! Search

    /// Gets the leaf of the `key`.
    fn leaf(&self, key: &[u8]) -> &LeafPage {
        let mut page: &Page = self.pages.page(self.root);
        loop {
            match page {
                Page::Inner(inner) => {
                    page = self.pages.page(inner.children()[inner.child_index(key)]);
                }
                Page::Leaf(leaf) => return leaf,
            }
        }
    }

    /// Gets the steps down to the leaf of the `key`, with the leaf.
    fn path(&self, key: &[u8]) -> (Vec<Step>, PageId) {
        let mut steps: Vec<Step> = Vec::default();
        let mut id: PageId = self.root;
        while let Page::Inner(inner) = self.pages.page(id) {
            let index: usize = inner.child_index(key);
            steps.push(Step { page: id, index });
            id = inner.children()[index];
        }
        (steps, id)
    }
}

impl Tree {
    //! Versions

    /// Gets the value of the `key` as of the `version`.
    ///
    /// # Note
    /// - The `version` is the current one or a pinned one.
    pub(crate) fn get_at(&self, key: &[u8], version: u64) -> Option<IndexEntry<'_>> {
        self.leaf(key).get(key)?.at(version)
    }

    /// Gets the entries between the `start` and the `end` as of the `version`, in the `direction`.
    ///
    /// # Note
    /// - The `version` is the current one or a pinned one.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    pub(crate) fn range_at<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
        version: u64,
    ) -> TreeRange<'a> {
        TreeRange::new(&self.pages, self.root, start, end, direction, version)
    }
}

impl Index for Tree {
    fn version(&self) -> u64 {
        self.version
    }

    fn get(&self, key: &[u8]) -> Option<IndexEntry<'_>> {
        self.get_at(key, self.version)
    }

    fn range<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
    ) -> impl Iterator<Item = (&'a [u8], IndexEntry<'a>)> {
        self.range_at(start, end, direction, self.version)
    }

    fn apply(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        debug_assert_eq!(sequence, self.version + 1);

        let horizon: u64 = self.horizon(sequence);
        self.version = sequence;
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
    }
}

impl Tree {
    //! Pins

    /// Pins the current version, so the tree keeps the values that a read as of it sees.
    ///
    /// # Note
    /// - It gives the version. Unpin it once its reads are done.
    pub(crate) fn pin(&self) -> u64 {
        *self.pins().entry(self.version).or_default() += 1;
        self.version
    }

    /// Unpins the `version`, after a pin of it.
    ///
    /// # Panics
    /// - If the `version` isn't pinned.
    pub(crate) fn unpin(&self, version: u64) {
        let mut pins: MutexGuard<BTreeMap<u64, usize>> = self.pins();
        debug_assert!(pins.contains_key(&version));

        if let Some(count) = pins.get_mut(&version) {
            *count -= 1;
            if *count == 0 {
                pins.remove(&version);
            }
        }
    }

    /// Checks whether a version is pinned.
    #[cfg(test)]
    pub(crate) fn is_pinned(&self) -> bool {
        !self.pins().is_empty()
    }

    /// Locks the pins.
    fn pins(&self) -> MutexGuard<'_, BTreeMap<u64, usize>> {
        self.pins.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gets the oldest version that a read can ask for once the commit with the `sequence` is made.
    fn horizon(&mut self, sequence: u64) -> u64 {
        let pins: &BTreeMap<u64, usize> =
            self.pins.get_mut().unwrap_or_else(PoisonError::into_inner);
        pins.first_key_value()
            .map_or(sequence, |(version, _)| *version)
    }
}

impl Tree {
    //! Write

    /// Writes the `value` of the `key` at the current version. No value deletes the key.
    ///
    /// # Note
    /// - The versions of the key that no read from the `horizon` on can see are dropped.
    fn write(&mut self, key: &[u8], value: Option<Vec<u8>>, horizon: u64) {
        let (steps, id): (Vec<Step>, PageId) = self.path(key);
        let version: u64 = self.version;
        let Page::Leaf(leaf) = self.pages.page_mut(id) else {
            return;
        };
        let mut retired: Vec<BlockId> = Vec::default();
        let is_written: bool = leaf.write(key, version, value, horizon, &mut retired);
        let is_stale: bool = leaf.get(key).is_some_and(|entry| entry.len() > 1);
        self.pages.retire(retired);
        if !is_written {
            return;
        }
        if is_stale {
            self.stale.push_back((version, key.to_vec()));
        }
        self.touch(&steps, id);
        self.balance(steps, id);
    }

    /// Deletes the keys between the `start` and the `end`.
    ///
    /// # Note
    /// - The versions of the keys that no read from the `horizon` on can see are dropped.
    fn delete_range(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>, horizon: u64) {
        let keys: Vec<Vec<u8>> = self
            .range(start, end, Direction::Forward)
            .map(|(key, _)| key.to_vec())
            .collect();
        for key in keys {
            self.write(&key, None, horizon);
        }
    }

    /// Drops the old values of keys that were kept for pins no read from the `horizon` on has.
    fn sweep(&mut self, horizon: u64) {
        while let Some((version, _)) = self.stale.front()
            && *version <= horizon
        {
            if let Some((_, key)) = self.stale.pop_front() {
                self.prune(&key, horizon);
            }
        }
    }

    /// Drops the versions of the `key` that no read from the `horizon` on can see.
    fn prune(&mut self, key: &[u8], horizon: u64) {
        let (steps, id): (Vec<Step>, PageId) = self.path(key);
        let mut retired: Vec<BlockId> = Vec::default();
        let is_pruned: bool = match self.pages.page_mut(id) {
            Page::Leaf(leaf) => leaf.prune(key, horizon, &mut retired),
            Page::Inner(_) => false,
        };
        self.pages.retire(retired);
        if is_pruned {
            self.touch(&steps, id);
            self.balance(steps, id);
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
    fn balance(&mut self, steps: Vec<Step>, id: PageId) {
        let page: &Page = self.pages.page(id);
        let cuts: Vec<usize> = page.cuts();
        if !cuts.is_empty() {
            self.split(steps, id, &cuts);
        } else if steps.is_empty() {
            self.shrink_root();
        } else if page.encoded_len() < Page::MIN_LEN {
            self.merge(steps);
        }
    }

    /// Splits the page with the `id` at the end of the `steps` at the `cuts`.
    ///
    /// # Note
    /// - The new pages go after it in its parent. A new root is made for a root that splits.
    fn split(&mut self, mut steps: Vec<Step>, id: PageId, cuts: &[usize]) {
        let pages: Vec<(Vec<u8>, Page)> = self.pages.page_mut(id).split(cuts);
        let children: Vec<(Vec<u8>, PageId)> = pages
            .into_iter()
            .map(|(key, page)| (key, self.pages.add(page)))
            .collect();
        let step: Step = steps.pop().unwrap_or_else(|| self.grow_root());
        if let Page::Inner(parent) = self.pages.page_mut(step.page) {
            parent.insert(step.index, children);
        }
        self.balance(steps, step.page);
    }

    /// Makes a new root with the old root as its only child, and gives the step down to it.
    fn grow_root(&mut self) -> Step {
        let root: Page = Page::Inner(InnerPage::new(self.root));
        self.root = self.pages.add(root);
        Step {
            page: self.root,
            index: 0,
        }
    }

    /// Merges the page at the end of the `steps` with a sibling, if the two fit in one page.
    fn merge(&mut self, mut steps: Vec<Step>) {
        let Some(step) = steps.pop() else {
            return;
        };
        let Some(index) = self.merge_index(step) else {
            return;
        };
        let Page::Inner(parent) = self.pages.page_mut(step.page) else {
            return;
        };
        let (key, right): (Vec<u8>, PageId) = parent.remove(index);
        let left: PageId = parent.children()[index];
        let right: Page = self.pages.remove(right);
        self.pages.page_mut(left).merge(key, right);
        self.pages.touch(left);
        self.balance(steps, step.page);
    }

    /// Gets the index of the child of the `step` that merges with the child after it.
    ///
    /// # Note
    /// - It's the child of the step, unless that's the last child. Then it's the one before.
    /// - It gives nothing if the parent has one child, or if the two don't fit in one page.
    fn merge_index(&self, step: Step) -> Option<usize> {
        let Page::Inner(parent) = self.pages.page(step.page) else {
            return None;
        };
        let index: usize = step.index.min(parent.keys().len().checked_sub(1)?);
        let left: &Page = self.pages.page(parent.children()[index]);
        let right: &Page = self.pages.page(parent.children()[index + 1]);
        let merged: usize = left.merged_len(&parent.keys()[index], right);
        (merged <= Page::MAX_LEN).then_some(index)
    }

    /// Replaces the root with its child while the root is an inner page with one child.
    fn shrink_root(&mut self) {
        while let Page::Inner(root) = self.pages.page(self.root)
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

    /// Encodes each page that changed since it was saved into new blocks of the `alloc`.
    ///
    /// # Note
    /// - The `alloc` gets a number of blocks, and gives the first of that many free ones in a row.
    /// - Each large value that no checkpoint wrote gets new blocks of the `alloc` as well.
    /// - The image's map of the free blocks is yet to be added.
    /// - Save the image once its checkpoint is on disk. If the checkpoint fails, retire its blocks.
    pub(crate) fn image(&self, mut alloc: impl FnMut(u64) -> BlockId) -> TreeImage {
        let clock: u64 = self.pages.clock();
        let retired: &[BlockId] = self.pages.retired();
        let mut image: TreeImage = TreeImage::new(self.version, clock, retired.len());
        image.add_freed(retired);
        image.add_freed(&self.map);
        let root: BlockId = self.encode(self.root, &mut alloc, &mut image);
        image.set_root(root);
        image
    }

    /// Encodes the page with the `id` into the `image`, after its children, if it changed.
    ///
    /// # Note
    /// - It gives the page's first block, which is new if it changed.
    /// - A page that didn't change has no changed pages below it. See [Tree::touch].
    fn encode(
        &self,
        id: PageId,
        alloc: &mut impl FnMut(u64) -> BlockId,
        image: &mut TreeImage,
    ) -> BlockId {
        if !self.pages.is_changed(id) {
            return self.pages.blocks(id)[0];
        }
        let page: &Page = self.pages.page(id);
        let children: Vec<BlockId> = self.encode_children(page, alloc, image);
        let bytes: Vec<u8> = page.encode(&children, &mut |key, version, value| {
            Self::new_run(alloc, image, key, version, value)
        });
        let count: u64 = BlockChain::blocks_for(bytes.len()) as u64;
        let first: BlockId = alloc(count);
        let blocks: Vec<BlockId> = first.run(count);
        image.add_freed(self.pages.blocks(id));
        image.add_page(PageImage { id, blocks, bytes });
        first
    }

    /// Encodes the children of the `page` into the `image`, and gives their first blocks.
    fn encode_children(
        &self,
        page: &Page,
        alloc: &mut impl FnMut(u64) -> BlockId,
        image: &mut TreeImage,
    ) -> Vec<BlockId> {
        match page {
            Page::Inner(inner) => inner
                .children()
                .iter()
                .map(|child| self.encode(*child, alloc, image))
                .collect(),
            Page::Leaf(_) => Vec::default(),
        }
    }

    /// Gives the large `value` of the `key` from the `version` a new run of the `alloc`.
    ///
    /// # Note
    /// - The value goes to the `image`, to write it to the run.
    fn new_run(
        alloc: &mut impl FnMut(u64) -> BlockId,
        image: &mut TreeImage,
        key: &[u8],
        version: u64,
        value: &[u8],
    ) -> ValueRun {
        let first: BlockId = alloc(ValueRun::blocks_for(value.len() as u64));
        let run: ValueRun = ValueRun::new(first, value);
        let key: Vec<u8> = key.to_vec();
        let bytes: Vec<u8> = value.to_vec();
        image.add_value(ValueImage {
            key,
            version,
            run,
            bytes,
        });
        run
    }

    /// Gives each page of the `image` its new blocks, once the image's checkpoint is on disk.
    ///
    /// # Note
    /// - It gives the blocks that no checkpoint on disk names now, which are free.
    /// - The old map's blocks are among them. The image's map takes its place.
    ///
    /// # Panics
    /// - If another image was saved since this one was made.
    pub(crate) fn save(&mut self, image: TreeImage) -> Vec<BlockId> {
        let time: u64 = image.clock();
        let mut free: Vec<BlockId> = self.pages.take_retired(image.retired());
        let (pages, values, map): (Vec<PageImage>, Vec<ValueImage>, Vec<BlockId>) =
            image.into_parts();
        free.extend(mem::replace(&mut self.map, map));
        for page in pages {
            free.extend(self.pages.save(page.id, time, page.blocks));
        }
        for value in values {
            self.save_run(value);
        }
        free
    }

    /// Gives the large value of the `value` image its run, unless the tree dropped the value.
    ///
    /// # Note
    /// - The run of a dropped value is retired, since the checkpoint on disk names it.
    fn save_run(&mut self, value: ValueImage) {
        let (_, id): (Vec<Step>, PageId) = self.path(&value.key);
        let is_saved: bool = match self.pages.page_mut(id) {
            Page::Leaf(leaf) => leaf.save_run(&value.key, value.version, value.run),
            Page::Inner(_) => false,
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

    /// Gets the blocks that the tree holds: its pages', its runs', the retired ones and its map's.
    #[cfg(test)]
    pub(crate) fn held_blocks(&self) -> Vec<BlockId> {
        let mut blocks: Vec<BlockId> = self.pages.held_blocks();
        blocks.extend(&self.map);
        let mut ids: Vec<PageId> = vec![self.root];
        while let Some(id) = ids.pop() {
            match self.pages.page(id) {
                Page::Inner(inner) => ids.extend(inner.children()),
                Page::Leaf(leaf) => blocks.extend(leaf.runs().flat_map(|run| run.blocks())),
            }
        }
        blocks
    }
}

impl Tree {
    //! Read

    /// Reads the tree of the `file` from the first block of its `root` page, as of the `version`.
    ///
    /// # Note
    /// - Its pages are saved, in the blocks they're read from.
    /// - Its old values are dropped at the next commit, since no read can see them.
    /// - The `map` has the blocks of the map of the free blocks of the tree's checkpoint.
    ///
    /// # Errors
    /// - [BlockChain::CORRUPT] if a page isn't whole, or the pages aren't a tree.
    pub(crate) async fn read(
        file: &impl BlockFile,
        root: BlockId,
        version: u64,
        map: Vec<BlockId>,
    ) -> Result<Self, Error> {
        let mut tree: Self = Self::without_pages(version);
        tree.map = map;
        let mut unread: Vec<Unread> = vec![Unread::root(root)];
        let mut leaf_depth: Option<usize> = None;
        while let Some(next) = unread.pop() {
            let (page, children, blocks): ReadPage = Self::read_page(file, next.block).await?;
            Self::check_depth(&page, next.depth, &mut leaf_depth)?;
            let id: PageId = tree.add_read(page, blocks, next.parent);
            unread.extend(next.children(id, children));
        }
        Ok(tree)
    }

    /// Reads the page that starts at the `first` block of the `file`, with its large values.
    ///
    /// # Note
    /// - It gives the page, the first block of each of its children, and its own blocks.
    ///
    /// # Errors
    /// - [BlockChain::CORRUPT] if the page or one of its large values isn't whole.
    async fn read_page(file: &impl BlockFile, first: BlockId) -> Result<ReadPage, Error> {
        let (bytes, blocks): (Vec<u8>, Vec<BlockId>) = BlockChain::read(file, first).await?;
        let (mut page, children): (Page, Vec<BlockId>) =
            Page::decode(&bytes).ok_or(BlockChain::CORRUPT)?;
        if let Page::Leaf(leaf) = &mut page {
            for (run, value) in leaf.unread_values() {
                *value = run.read(file).await?;
            }
        }
        Ok((page, children, blocks))
    }

    /// Checks the `depth` of the `page`, when the leaves read before it are at the `leaf_depth`.
    ///
    /// # Errors
    /// - [BlockChain::CORRUPT] if it's a leaf at another depth, or an inner page that is too deep.
    fn check_depth(page: &Page, depth: usize, leaf_depth: &mut Option<usize>) -> Result<(), Error> {
        let is_bad: bool = match page {
            Page::Leaf(_) => *leaf_depth.get_or_insert(depth) != depth,
            Page::Inner(_) => depth >= Self::MAX_DEPTH,
        };
        if is_bad {
            return Err(BlockChain::CORRUPT);
        }
        Ok(())
    }

    /// Adds the `page` that was read from the `blocks`, as the next child of its `parent`.
    ///
    /// # Note
    /// - A page without a parent is the root.
    /// - Its keys with old values are queued, to drop those values.
    fn add_read(&mut self, page: Page, blocks: Vec<BlockId>, parent: Option<PageId>) -> PageId {
        if let Page::Leaf(leaf) = &page {
            let version: u64 = self.version;
            let stale = leaf.entries().iter().filter(|entry| entry.len() > 1);
            self.stale
                .extend(stale.map(|entry| (version, entry.key.clone())));
        }
        let id: PageId = self.pages.add_saved(page, blocks);
        match parent.map(|parent| self.pages.page_mut(parent)) {
            Some(Page::Inner(inner)) => inner.add_child(id),
            Some(Page::Leaf(_)) => {}
            None => self.root = id,
        }
        id
    }
}

impl Unread {
    //! Construction

    /// Creates the [Unread] root page that starts at the `block`.
    fn root(block: BlockId) -> Self {
        Self {
            block,
            parent: None,
            depth: 0,
        }
    }

    /// Creates the [Unread] children of this page, once it's read as the page with the `id`.
    ///
    /// # Note
    /// - Each child starts at one of the `blocks`.
    /// - They come last to first, so a stack pops them in order.
    fn children(&self, id: PageId, blocks: Vec<BlockId>) -> impl Iterator<Item = Self> {
        let depth: usize = self.depth + 1;
        let child = move |block: BlockId| Self {
            block,
            parent: Some(id),
            depth,
        };
        blocks.into_iter().rev().map(child)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Bounds;
    use crate::disk::{BlockAllocator, FreeMap, LeafEntry, MemoryFile, StoreHeader};
    use crate::store::suite::{Random, block_on};

    /// The version and value of each key, as a tree should have them.
    type Model = BTreeMap<Vec<u8>, (u64, Vec<u8>)>;

    /// An entry as its key, version and value.
    type Entry<'a> = (&'a [u8], u64, &'a [u8]);

    /// Checks the pages under the page with the `id`, and gives their depth.
    ///
    /// # Note
    /// - Each key is at least the `low` key and below the `high` key.
    fn audit(tree: &Tree, id: PageId, low: Option<&[u8]>, high: Option<&[u8]>) -> usize {
        let page: &Page = tree.pages.page(id);
        assert!(page.cuts().is_empty(), "page: {id:?}");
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
            entries.map(|(key, (version, value))| (key.as_slice(), *version, value.as_slice()));
        match direction {
            Direction::Forward => entries.collect(),
            Direction::Reverse => entries.rev().collect(),
        }
    }

    /// Gets the entries of the `tree` between the `start` and the `end`, in the `direction`.
    fn tree_range<'a>(
        tree: &'a Tree,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
    ) -> Vec<Entry<'a>> {
        tree.range(start, end, direction)
            .map(|(key, entry)| (key, entry.version, entry.value))
            .collect()
    }

    /// Checks the pages of the `tree`, and that it has the `model`'s entries as of the `version`.
    fn check(tree: &Tree, model: &Model, version: u64) {
        audit(tree, tree.root, None, None);
        for direction in [Direction::Forward, Direction::Reverse] {
            let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
            let expected: Vec<Entry> = model_range(model, start, end, direction);
            let entries = tree.range_at(start, end, direction, version);
            let entries: Vec<Entry> = entries
                .map(|(key, at)| (key, at.version, at.value))
                .collect();
            assert_eq!(entries, expected, "version: {version}, {direction:?}");
        }
        for (key, (written, value)) in model {
            let expected: IndexEntry = IndexEntry {
                version: *written,
                value,
            };
            assert_eq!(
                tree.get_at(key, version),
                Some(expected),
                "version: {version}, key: {key:?}"
            );
        }
    }

    /// Gets the entries of the leaves under the page with the `id`, in key order.
    fn leaf_entries(tree: &Tree, id: PageId) -> Vec<&LeafEntry> {
        match tree.pages.page(id) {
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
                let entries: Vec<Entry> = tree_range(tree, start, end, direction);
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
        let Page::Inner(root) = tree.pages.page(tree.root) else {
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
                    let entries: Vec<Entry> = tree_range(&tree, *start, *end, direction);
                    assert_eq!(entries, expected, "{start:?}..{end:?}, {direction:?}");
                }
            }
        }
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
        assert!(tree.pages.page(tree.root).is_leaf());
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
            let map: FreeMap = self.allocator.free_map(freed);
            image.add_map(&map, |count| self.allocator.alloc_run(count));
            self.pending = Some((image, model.clone()));
        }

        /// Writes the pending checkpoint, then saves it in the `tree` and frees what it gives.
        fn finish(&mut self, tree: &mut Tree) {
            let Some((image, model)) = self.pending.take() else {
                return;
            };
            block_on(image.write(&self.file)).unwrap();
            self.check();
            let saved: Saved = Saved {
                root: image.root(),
                map: image.map(),
                version: image.version(),
            };
            self.saved = Some((saved, model));
            for block in tree.save(image) {
                self.allocator.free_run(block.index()..block.index() + 1);
            }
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
                check(&read, model, saved.version);
                check_map(&self.file, &read, saved.map);
            }
        }

        /// Checks that each block is held by the `tree`, or the pending checkpoint, or is free.
        fn check_blocks(&self, tree: &Tree) {
            let mut blocks: Vec<BlockId> = tree.held_blocks();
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
        block_on(Tree::read(file, root, version, Vec::default())).unwrap()
    }

    /// Checks that the map of the `file` from its `first` block has each block the `tree` doesn't.
    ///
    /// # Note
    /// - The tree is read from the file, without its map's blocks.
    fn check_map(file: &MemoryFile, tree: &Tree, first: BlockId) {
        let (map, _): (FreeMap, Vec<BlockId>) = block_on(FreeMap::read(file, first)).unwrap();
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
                check(&tree, &model, version);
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
        // The root, the value's run, and the map.
        assert_eq!(tree.held_blocks().len(), 1 + 5 + 1);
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
        check(&read, &model, 1);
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
        let mut inner: InnerPage = InnerPage::new(PageId::new(0));
        inner.insert(0, vec![(b"m".to_vec(), PageId::new(1))]);
        Page::Inner(inner).encode(&children.map(BlockId::new), &mut no_run)
    }

    #[test]
    fn read_a_broken_tree() {
        let leaf: Vec<u8> = Page::default().encode(&[], &mut no_run);
        let test_cases: &[(&str, &[Vec<u8>])] = &[
            ("a root that names itself", &[inner_bytes([0, 0])]),
            (
                "leaves at two depths",
                &[inner_bytes([1, 2]), leaf.clone(), inner_bytes([1, 1])],
            ),
            ("not a page", &[b"not a page".to_vec()]),
        ];
        for (name, pages) in test_cases {
            let file: MemoryFile = MemoryFile::new();
            for (index, bytes) in (0..).zip(pages.iter()) {
                let blocks: [BlockId; 1] = [BlockId::new(index)];
                block_on(BlockChain::write(&file, &blocks, bytes)).unwrap();
            }
            let read: Result<Tree, Error> =
                block_on(Tree::read(&file, BlockId::new(0), 1, Vec::default()));
            assert_eq!(read.err(), Some(BlockChain::CORRUPT), "case: {name}");
        }
        let file: MemoryFile = MemoryFile::new();
        block_on(BlockChain::write(&file, &[BlockId::new(0)], &leaf)).unwrap();
        assert!(block_on(Tree::read(&file, BlockId::new(0), 1, Vec::default())).is_ok());
    }
}
