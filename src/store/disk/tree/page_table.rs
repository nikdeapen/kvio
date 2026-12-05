use crate::disk::{BlockId, MissingPage, Page, PageId, PageSet};
use std::collections::BTreeMap;
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};

/// The pages of a [Tree](crate::disk::Tree) by id, with where each one is in the file.
///
/// # Note
/// - The id of a removed page goes to a page added later.
/// - A page has changed unless the file has a copy of it as it is now.
/// - A clock counts the adds, changes and removes. Each page has the times of its own.
/// - A removed page's blocks are retired, and freed once a checkpoint without them is on disk.
/// - A page can be in the file and yet to be read. Then only its first block is known.
/// - Each page counts for bytes of memory: its slot, and the page itself while it's in memory.
/// - A page that is as its copy can be dropped from memory. Then it's yet to be read again.
/// - Each use of a page is counted, so the least recently used pages are dropped first.
/// - The pages used after a count of uses can be held, so they aren't dropped while held.
/// - The pages that can be dropped are picked from the ones in memory that are as their copy.
/// - The table keeps those apart from the changed ones, so a pick looks at no other page.
#[derive(Debug, Default)]
pub(crate) struct PageTable {
    slots: Vec<Slot>,

    /// The ids of the removed pages.
    free: Vec<PageId>,

    /// The time of the last add, change, remove or drop.
    clock: u64,

    /// The blocks that no page has, which the file's checkpoint may still name.
    retired: Vec<BlockId>,

    /// The number of bytes that the pages count for. See [PageTable::memory_len].
    memory_len: usize,

    /// The pages that may have changed in memory since their lengths were counted.
    resized: Vec<PageId>,

    /// The number of uses of the pages so far.
    uses: AtomicU64,

    /// The counts of uses after which the pages used are held, each with its number of holds.
    holds: BTreeMap<u64, usize>,

    /// The pages in memory that are as their copy in the file.
    unchanged: PageSet,

    /// The changed pages in memory.
    changed: PageSet,
}

/// A page of a [PageTable], with its copy in the file.
#[derive(Debug, Default)]
struct Slot {
    /// The page, unless it's yet to be read from the file.
    page: Option<Page>,

    level: u8,

    /// The blocks of the page's copy in the file. A page that was never saved has none.
    blocks: Vec<BlockId>,

    /// The time the page was added, or removed or dropped from memory if it was since.
    added: u64,

    /// The time the page last changed.
    changed: u64,

    /// The time the page was as its copy in the file is.
    saved: u64,

    /// The number of bytes that the page counted for when it was last counted.
    len: usize,

    /// The number of uses of the table's pages when the page was last used.
    used: AtomicU64,
}

impl Slot {
    //! Constants

    /// The number of bytes that the slot of a page counts for, with the page's first block.
    const LEN: usize = mem::size_of::<Self>() + mem::size_of::<BlockId>();
}

impl PageTable {
    //! Properties

    /// Gets the page with the `id`.
    ///
    /// # Errors
    /// - The [MissingPage] if the page is yet to be read from the file.
    ///
    /// # Panics
    /// - If the table doesn't have a page with the `id`.
    pub(crate) fn page(&self, id: PageId) -> Result<&Page, MissingPage> {
        let slot: &Slot = &self.slots[id.index()];
        self.use_slot(slot);
        if let Some(page) = &slot.page {
            return Ok(page);
        }
        Err(MissingPage {
            id,
            block: slot.blocks[0],
            added: slot.added,
            level: slot.level,
        })
    }

    /// Marks the `slot` as used now.
    fn use_slot(&self, slot: &Slot) {
        let uses: u64 = self.uses.fetch_add(1, Ordering::Relaxed) + 1;
        slot.used.store(uses, Ordering::Relaxed);
    }

    /// Gets the page with the `id` to change it, unless it's yet to be read from the file.
    ///
    /// # Note
    /// - It doesn't mark the page as changed. See [PageTable::touch].
    /// - Its length is counted again at the next count. See [PageTable::count_lens].
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page_mut(&mut self, id: PageId) -> Option<&mut Page> {
        self.resized.push(id);
        self.slots[id.index()].page.as_mut()
    }

    /// Checks whether the `missing` page is still yet to be read, in the same place in the file.
    pub(crate) fn is_missing(&self, missing: &MissingPage) -> bool {
        let slot: &Slot = &self.slots[missing.id.index()];
        let is_same: bool =
            slot.added == missing.added && slot.blocks.first() == Some(&missing.block);
        is_same && slot.page.is_none()
    }

    /// Gets a page that is yet to be read from the file.
    #[cfg(test)]
    pub(crate) fn unread(&self) -> Option<MissingPage> {
        let ids = (0..self.slots.len()).map(PageId::new);
        let mut ids = ids.filter(|id| !self.free.contains(id));
        ids.find_map(|id| self.page(id).err())
    }

    /// Gets the level of the page with the `id`, even if it's yet to be read.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn level(&self, id: PageId) -> u8 {
        self.slots[id.index()].level
    }

    /// Checks whether the page with the `id` changed since it was saved.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn is_changed(&self, id: PageId) -> bool {
        let slot: &Slot = &self.slots[id.index()];
        slot.changed > slot.saved
    }

    /// Gets the blocks of the copy in the file of the page with the `id`.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn blocks(&self, id: PageId) -> &[BlockId] {
        &self.slots[id.index()].blocks
    }

    /// Gets the time of the last add, change or remove.
    pub(crate) fn clock(&self) -> u64 {
        self.clock
    }

    /// Gets the retired blocks, oldest first.
    pub(crate) fn retired(&self) -> &[BlockId] {
        &self.retired
    }

    /// Gets the blocks that the table holds: its pages' blocks, and the retired ones.
    #[cfg(test)]
    pub(crate) fn held_blocks(&self) -> Vec<BlockId> {
        let pages = self.slots.iter().flat_map(|slot| slot.blocks.iter());
        pages.chain(&self.retired).copied().collect()
    }

    /// Gets the number of pages.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }
}

impl PageTable {
    //! Change

    /// Moves the clock on, and gives the new time.
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Adds the `page`, which has changed, and gives its id.
    pub(crate) fn add(&mut self, page: Page) -> PageId {
        let level: u8 = page.level();
        self.add_slot(Some(page), level, Vec::default())
    }

    /// Adds the page at the `level` whose copy in the file starts at the `block`.
    ///
    /// # Note
    /// - It's yet to be read. It's given as the [MissingPage] to read.
    pub(crate) fn add_unread(&mut self, block: BlockId, level: u8) -> MissingPage {
        let id: PageId = self.add_slot(None, level, vec![block]);
        let slot: &Slot = &self.slots[id.index()];
        MissingPage {
            id,
            block,
            added: slot.added,
            level,
        }
    }

    /// Adds the `page` at the `level` with the `blocks` of its copy, and gives its id.
    ///
    /// # Note
    /// - A page with blocks is as its copy is. A page without them has changed.
    /// - Its slot counts from now on, until the page leaves the table.
    fn add_slot(&mut self, page: Option<Page>, level: u8, blocks: Vec<BlockId>) -> PageId {
        let time: u64 = self.tick();
        let saved: u64 = if blocks.is_empty() { 0 } else { time };
        let len: usize = page.as_ref().map_or(0, Page::memory_len);
        self.memory_len += len + Slot::LEN;
        let slot: Slot = Slot {
            page,
            level,
            blocks,
            added: time,
            changed: time,
            saved,
            len,
            used: AtomicU64::new(self.uses.fetch_add(1, Ordering::Relaxed) + 1),
        };
        let id: PageId = self.set_slot(slot);
        self.place(id);
        id
    }

    /// Puts the `slot` in the place of a removed page, or after the others, and gives its id.
    fn set_slot(&mut self, slot: Slot) -> PageId {
        match self.free.pop() {
            Some(id) => {
                self.slots[id.index()] = slot;
                id
            }
            None => {
                self.slots.push(slot);
                PageId::new(self.slots.len() - 1)
            }
        }
    }

    /// Places the page with the `id` among the pages that are as it is now.
    ///
    /// # Note
    /// - A page in memory is among the unchanged pages, or among the changed ones.
    /// - A page that isn't in memory is among neither.
    fn place(&mut self, id: PageId) {
        let slot: &Slot = &self.slots[id.index()];
        let is_in_memory: bool = slot.page.is_some();
        let is_changed: bool = slot.changed > slot.saved;
        self.unchanged.set(id, is_in_memory && !is_changed);
        self.changed.set(id, is_in_memory && is_changed);
    }

    /// Marks the page with the `id` as changed.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn touch(&mut self, id: PageId) {
        let was_changed: bool = self.is_changed(id);
        self.slots[id.index()].changed = self.tick();
        if !was_changed {
            self.place(id);
        }
    }

    /// Removes the page with the `id`, and gives it.
    ///
    /// # Note
    /// - The blocks of its copy are retired.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`, or the page is yet to be read.
    pub(crate) fn remove(&mut self, id: PageId) -> Option<Page> {
        debug_assert!(self.slots[id.index()].page.is_some());

        let time: u64 = self.tick();
        let slot: Slot = mem::take(&mut self.slots[id.index()]);
        self.slots[id.index()].added = time;
        self.memory_len -= slot.len + Slot::LEN;
        self.retired.extend(slot.blocks);
        self.free.push(id);
        self.place(id);
        slot.page
    }

    /// Puts the `page` that was read from the `blocks` in the place of the `missing` page.
    ///
    /// # Note
    /// - It counts as used now.
    ///
    /// # Panics
    /// - If the page isn't missing there now. See [PageTable::is_missing].
    pub(crate) fn add_read(&mut self, missing: &MissingPage, page: Page, blocks: Vec<BlockId>) {
        debug_assert!(self.is_missing(missing));

        let used: u64 = self.uses.fetch_add(1, Ordering::Relaxed) + 1;
        let slot: &mut Slot = &mut self.slots[missing.id.index()];
        slot.len = page.memory_len();
        self.memory_len += slot.len;
        slot.page = Some(page);
        slot.blocks = blocks;
        slot.used.store(used, Ordering::Relaxed);
        self.place(missing.id);
    }
}

impl PageTable {
    //! Memory

    /// Gets the number of bytes that the pages count for, as of the last count.
    ///
    /// # Note
    /// - A page in memory counts for its bytes. See [Page::memory_len].
    /// - Each page counts for its slot too, even while it's yet to be read.
    pub(crate) fn memory_len(&self) -> usize {
        self.memory_len
    }

    /// Gets the number of bytes that the pages count for now, by counting each one.
    #[cfg(test)]
    pub(crate) fn pages_len(&self) -> usize {
        let pages = self.slots.iter().filter_map(|slot| slot.page.as_ref());
        pages.map(Page::memory_len).sum::<usize>() + self.len() * Slot::LEN
    }

    /// Checks whether each page is among the pages that are as it is, and no other page is.
    #[cfg(test)]
    pub(crate) fn is_placed(&self) -> bool {
        let is_unchanged = |slot: &Slot| slot.page.is_some() && slot.changed <= slot.saved;
        let is_changed = |slot: &Slot| slot.page.is_some() && slot.changed > slot.saved;
        let ids_of = |is_member: &dyn Fn(&Slot) -> bool| -> Vec<PageId> {
            let slots = self.slots.iter().enumerate();
            let members = slots.filter(|(_, slot)| is_member(slot));
            members.map(|(index, _)| PageId::new(index)).collect()
        };
        self.unchanged.ids().eq(ids_of(&is_unchanged)) && self.changed.ids().eq(ids_of(&is_changed))
    }

    /// Counts the lengths of the pages that may have changed since they were counted.
    pub(crate) fn count_lens(&mut self) {
        for id in mem::take(&mut self.resized) {
            let slot: &mut Slot = &mut self.slots[id.index()];
            let len: usize = slot.page.as_ref().map_or(0, Page::memory_len);
            self.memory_len = self.memory_len - slot.len + len;
            slot.len = len;
        }
    }

    /// Gets the number of uses of the pages so far.
    pub(crate) fn uses(&self) -> u64 {
        self.uses.load(Ordering::Relaxed)
    }

    /// Holds the pages used after the `uses` count, until the hold is released.
    pub(crate) fn hold(&mut self, uses: u64) {
        *self.holds.entry(uses).or_default() += 1;
    }

    /// Releases a hold of the pages used after the `uses` count.
    ///
    /// # Panics
    /// - If there is no such hold.
    pub(crate) fn release(&mut self, uses: u64) {
        debug_assert!(self.holds.contains_key(&uses));

        if let Some(count) = self.holds.get_mut(&uses) {
            *count -= 1;
            if *count == 0 {
                self.holds.remove(&uses);
            }
        }
    }

    /// Drops pages from memory until they count for the `target` number of bytes or fewer.
    ///
    /// # Note
    /// - It drops the least recently used pages first. Each one is yet to be read once dropped.
    /// - It drops only pages that are as their copy in the file is.
    /// - It leaves the held pages, and inner pages with children in memory.
    /// - A dropped inner page's children leave the table, so their slots count no more.
    pub(crate) fn drop_pages(&mut self, target: usize) {
        while self.memory_len > target {
            let mut droppable: Vec<(u64, PageId)> = self.droppable();
            if droppable.is_empty() {
                return;
            }
            droppable.sort_unstable_by_key(|(used, _)| *used);
            for (_, id) in droppable {
                if self.memory_len <= target {
                    return;
                }
                self.drop_page(id);
            }
        }
    }

    /// Gets the pages that can be dropped now, each with the number of uses at its last use.
    ///
    /// # Note
    /// - It looks at the pages in memory that are as their copy, not at every page.
    fn droppable(&self) -> Vec<(u64, PageId)> {
        let held: u64 = self.holds.keys().next().copied().unwrap_or(u64::MAX);
        let ids = self.unchanged.ids();
        let ids = ids.filter(|id| !self.has_child_in_memory(*id));
        let used = ids.map(|id| (self.slots[id.index()].used.load(Ordering::Relaxed), id));
        used.filter(|(used, _)| *used <= held).collect()
    }

    /// Checks whether the page with the `id` is an inner page with a child in memory.
    fn has_child_in_memory(&self, id: PageId) -> bool {
        let is_in_memory = |child: &PageId| self.slots[child.index()].page.is_some();
        match &self.slots[id.index()].page {
            Some(Page::Inner(inner)) => inner.children().iter().any(is_in_memory),
            _ => false,
        }
    }

    /// Gets changed pages that count for the `excess` number of bytes, least recently used first.
    ///
    /// # Note
    /// - It gives pages that can be dropped once written. See [PageTable::is_written_early].
    /// - It gives fewer if those pages count for fewer bytes.
    /// - It looks at the changed pages in memory, not at every page.
    pub(crate) fn changed_pages(&self, excess: usize) -> Vec<PageId> {
        let ids = self.changed.ids();
        let ids = ids.filter(|id| self.is_written_early(*id));
        let mut pages: Vec<(u64, PageId)> = ids
            .map(|id| (self.slots[id.index()].used.load(Ordering::Relaxed), id))
            .collect();
        pages.sort_unstable_by_key(|(used, _)| *used);
        let mut len: usize = 0;
        let taken = pages.into_iter().take_while(|(_, id)| {
            let is_short: bool = len < excess;
            len += self.slots[id.index()].len;
            is_short
        });
        taken.map(|(_, id)| id).collect()
    }

    /// Checks whether an early write takes the page with the `id`, if it changed.
    ///
    /// # Note
    /// - It takes a leaf, unless the leaf has no entries.
    /// - It takes an inner page once no child of it is in memory, so each child is as its copy.
    fn is_written_early(&self, id: PageId) -> bool {
        match &self.slots[id.index()].page {
            Some(Page::Leaf(leaf)) => !leaf.entries().is_empty(),
            Some(Page::Inner(_)) => !self.has_child_in_memory(id),
            None => false,
        }
    }

    /// Drops the page with the `id` from memory. Then it's yet to be read from its copy.
    ///
    /// # Note
    /// - An inner page's children are yet to be read. They leave the table, as its copy has them.
    fn drop_page(&mut self, id: PageId) {
        let time: u64 = self.tick();
        let slot: &mut Slot = &mut self.slots[id.index()];
        let page: Option<Page> = slot.page.take();
        slot.added = time;
        self.memory_len -= mem::take(&mut slot.len);
        self.place(id);
        if let Some(Page::Inner(inner)) = page {
            for child in inner.children() {
                self.free_slot(*child);
            }
        }
    }

    /// Frees the slot of the page with the `id`, which is yet to be read. Its blocks stay as is.
    fn free_slot(&mut self, id: PageId) {
        debug_assert!(self.slots[id.index()].page.is_none());

        let added: u64 = self.tick();
        self.slots[id.index()] = Slot {
            added,
            ..Slot::default()
        };
        self.memory_len -= Slot::LEN;
        self.free.push(id);
    }
}

impl PageTable {
    //! Saves

    /// Gives the page with the `id` the `blocks` of its copy as of the `time`, once it's on disk.
    ///
    /// # Note
    /// - A page that changed after the `time` stays changed.
    /// - A page that was removed after it retires the blocks.
    /// - It gives the blocks of the page's old copy, which no checkpoint names now.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn save(&mut self, id: PageId, time: u64, blocks: Vec<BlockId>) -> Vec<BlockId> {
        let slot: &mut Slot = &mut self.slots[id.index()];
        if slot.added > time {
            self.retired.extend(blocks);
            return Vec::default();
        }
        slot.saved = time;
        let old: Vec<BlockId> = mem::replace(&mut slot.blocks, blocks);
        self.place(id);
        old
    }

    /// Gives the page with the `id` the `blocks` of the copy that an early write made of it.
    ///
    /// # Note
    /// - The copy is of the page as of the `time`.
    /// - A page that changed or was removed since then leaves the copy. Its blocks are retired.
    /// - Else the page's old blocks are retired.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn save_early(&mut self, id: PageId, time: u64, blocks: Vec<BlockId>) {
        let slot: &mut Slot = &mut self.slots[id.index()];
        if slot.added > time || slot.changed > time {
            self.retired.extend(blocks);
            return;
        }
        slot.saved = time;
        let old: Vec<BlockId> = mem::replace(&mut slot.blocks, blocks);
        self.retired.extend(old);
        self.place(id);
    }

    /// Retires the `blocks`.
    pub(crate) fn retire(&mut self, blocks: Vec<BlockId>) {
        self.retired.extend(blocks);
    }

    /// Takes the first `count` retired blocks, once a checkpoint without them is on disk.
    ///
    /// # Panics
    /// - If fewer blocks are retired.
    pub(crate) fn take_retired(&mut self, count: usize) -> Vec<BlockId> {
        self.retired.drain(..count).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{InnerPage, LeafPage};
    use crate::store::suite::Random;

    #[test]
    fn add_reuses_removed_ids() {
        let mut table: PageTable = PageTable::default();
        let ids: Vec<PageId> = (0..3).map(|_| table.add(Page::default())).collect();
        assert_eq!(ids, [PageId::new(0), PageId::new(1), PageId::new(2)]);
        assert!(matches!(table.remove(ids[1]), Some(Page::Leaf(_))));
        assert_eq!(table.len(), 2);
        let inner: Page = Page::Inner(InnerPage::new(ids[0], 1));
        assert_eq!(table.add(inner), ids[1]);
        assert!(matches!(table.page(ids[1]), Ok(Page::Inner(_))));
        assert_eq!(table.add(Page::Leaf(LeafPage::default())), PageId::new(3));
        assert_eq!(table.len(), 4);
    }

    /// Makes the blocks with the `indexes`.
    fn blocks(indexes: &[u64]) -> Vec<BlockId> {
        indexes.iter().map(|index| BlockId::new(*index)).collect()
    }

    #[test]
    fn save_marks_pages_unchanged() {
        let mut table: PageTable = PageTable::default();
        let page: PageId = table.add(Page::default());
        assert!(table.is_changed(page));
        let time: u64 = table.clock();
        assert_eq!(table.save(page, time, blocks(&[4])), []);
        assert!(!table.is_changed(page));
        table.touch(page);
        assert!(table.is_changed(page));
        let time: u64 = table.clock();
        table.touch(page);
        assert_eq!(table.save(page, time, blocks(&[5, 6])), blocks(&[4]));
        assert!(table.is_changed(page));
        assert_eq!(table.blocks(page), blocks(&[5, 6]));
    }

    #[test]
    fn removed_pages_retire_their_blocks() {
        let mut table: PageTable = PageTable::default();
        let saved: MissingPage = table.add_unread(BlockId::new(2), 0);
        table.add_read(&saved, Page::default(), blocks(&[2]));
        let saved: PageId = saved.id;
        let changed: PageId = table.add(Page::default());
        assert!(!table.is_changed(saved));
        let time: u64 = table.clock();
        table.remove(saved);
        table.remove(changed);
        assert_eq!(table.add(Page::default()), changed);
        assert_eq!(table.save(saved, time, blocks(&[7])), []);
        assert_eq!(table.save(changed, time, blocks(&[8])), []);
        assert!(table.is_changed(changed));
        assert_eq!(table.retired().len(), 3);
        assert_eq!(table.take_retired(2), blocks(&[2, 7]));
        assert_eq!(table.take_retired(1), blocks(&[8]));
    }

    /// Makes a leaf with a value of the `key`.
    fn leaf(key: &[u8]) -> Page {
        let mut leaf: LeafPage = LeafPage::default();
        assert!(leaf.write(key, 1, Some(b"value".to_vec()), 0, &mut Vec::default()));
        Page::Leaf(leaf)
    }

    /// Adds the `page` to the `table`, as read from the block with the `index`, and gives its id.
    fn add_read_page(table: &mut PageTable, page: Page, index: u64) -> PageId {
        let missing: MissingPage = table.add_unread(BlockId::new(index), page.level());
        table.add_read(&missing, page, blocks(&[index]));
        missing.id
    }

    /// Checks which of the pages with the `ids` are in memory.
    fn in_memory(table: &PageTable, ids: &[PageId]) -> Vec<bool> {
        ids.iter().map(|id| table.page(*id).is_ok()).collect()
    }

    #[test]
    fn drop_pages_drops_the_least_recently_used_first() {
        let mut table: PageTable = PageTable::default();
        let ids: Vec<PageId> = (0..4)
            .map(|index| add_read_page(&mut table, leaf(b"a"), index))
            .collect();
        let (len, slots): (usize, usize) = (leaf(b"a").memory_len(), 4 * Slot::LEN);
        assert_eq!(table.memory_len(), slots + 4 * len);
        assert_eq!(in_memory(&table, &[ids[0], ids[2]]), [true, true]);
        table.drop_pages(slots + 2 * len);
        assert_eq!(in_memory(&table, &ids), [true, false, true, false]);
        assert_eq!(table.memory_len(), slots + 2 * len);
    }

    #[test]
    fn held_and_changed_pages_stay() {
        let mut table: PageTable = PageTable::default();
        let old: PageId = add_read_page(&mut table, leaf(b"a"), 0);
        let uses: u64 = table.uses();
        table.hold(uses);
        let held: PageId = add_read_page(&mut table, leaf(b"b"), 1);
        let changed: PageId = table.add(leaf(b"c"));
        table.drop_pages(0);
        assert_eq!(
            in_memory(&table, &[old, held, changed]),
            [false, true, true]
        );
        table.release(uses);
        table.drop_pages(0);
        assert_eq!(
            in_memory(&table, &[old, held, changed]),
            [false, false, true]
        );
    }

    #[test]
    fn a_dropped_inner_page_frees_its_children() {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(1), 0);
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let inner: PageId = add_read_page(&mut table, inner, 0);
        table.add_read(&child, leaf(b"a"), blocks(&[1]));
        assert_eq!(table.len(), 2);
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[inner]), [false]);
        assert_eq!(table.len(), 1);
        assert_eq!(table.add_unread(BlockId::new(2), 0).id, child.id);
        assert_eq!(table.retired(), []);
    }

    #[test]
    fn a_slot_counts_until_its_page_leaves_the_table() {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(1), 0);
        assert_eq!(table.memory_len(), Slot::LEN);
        assert!(Slot::LEN > mem::size_of::<Slot>());
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let with_inner: usize = 2 * Slot::LEN + inner.memory_len();
        let inner: PageId = add_read_page(&mut table, inner, 0);
        assert_eq!(table.memory_len(), with_inner);
        table.add_read(&child, leaf(b"a"), blocks(&[1]));
        assert_eq!(table.memory_len(), with_inner + leaf(b"a").memory_len());
        table.drop_pages(with_inner);
        assert_eq!(in_memory(&table, &[inner]), [true]);
        assert_eq!(table.memory_len(), with_inner);
        table.drop_pages(0);
        assert_eq!((table.memory_len(), table.len()), (Slot::LEN, 1));
        assert_eq!(table.memory_len(), table.pages_len());
    }

    #[test]
    fn a_removed_page_counts_no_more() {
        let mut table: PageTable = PageTable::default();
        let page: PageId = table.add(leaf(b"a"));
        assert_eq!(table.memory_len(), Slot::LEN + leaf(b"a").memory_len());
        assert!(table.remove(page).is_some());
        assert_eq!((table.memory_len(), table.pages_len()), (0, 0));
    }

    #[test]
    fn count_lens_counts_pages_that_changed_in_memory() {
        let mut table: PageTable = PageTable::default();
        let page: PageId = table.add(Page::default());
        let empty: usize = table.memory_len();
        let Some(Page::Leaf(leaf)) = table.page_mut(page) else {
            panic!("the page is a leaf");
        };
        assert!(leaf.write(b"a", 1, Some(vec![1; 2000]), 0, &mut Vec::default()));
        assert_eq!(table.memory_len(), empty);
        table.count_lens();
        let len: usize = table.page(page).map(Page::memory_len).unwrap();
        assert!(len > 2000, "len: {len}");
        assert_eq!(table.memory_len(), Slot::LEN + len);
    }

    #[test]
    fn save_early_takes_the_blocks_of_unchanged_pages() {
        let mut table: PageTable = PageTable::default();
        let page: PageId = table.add(Page::default());
        let time: u64 = table.clock();
        table.touch(page);
        table.save_early(page, time, blocks(&[3]));
        assert!(table.is_changed(page) && table.blocks(page).is_empty());
        let time: u64 = table.clock();
        table.save_early(page, time, blocks(&[4]));
        assert!(!table.is_changed(page));
        assert_eq!(table.blocks(page), blocks(&[4]));
        table.save_early(page, time, blocks(&[5]));
        assert_eq!(table.blocks(page), blocks(&[5]));
        table.remove(page);
        table.save_early(page, time, blocks(&[6]));
        assert_eq!(table.retired(), blocks(&[3, 4, 5, 6]));
    }

    #[test]
    fn changed_pages_are_the_least_recently_used_first() {
        let mut table: PageTable = PageTable::default();
        let leaves: Vec<PageId> = (0..4).map(|_| table.add(leaf(b"a"))).collect();
        let _: PageId = table.add(Page::default());
        let _: PageId = add_read_page(&mut table, leaf(b"b"), 0);
        assert_eq!(in_memory(&table, &[leaves[0]]), [true]);
        let len: usize = leaf(b"a").memory_len();
        let test_cases: &[(usize, &[PageId])] = &[
            (0, &[]),
            (1, &[leaves[1]]),
            (len, &[leaves[1]]),
            (len + 1, &[leaves[1], leaves[2]]),
            (10 * len, &[leaves[1], leaves[2], leaves[3], leaves[0]]),
        ];
        for (excess, expected) in test_cases {
            assert_eq!(table.changed_pages(*excess), *expected, "excess: {excess}");
        }
    }

    #[test]
    fn unread_pages_are_missing_until_read() {
        let mut table: PageTable = PageTable::default();
        let missing: MissingPage = table.add_unread(BlockId::new(9), 2);
        let expected: MissingPage = MissingPage {
            id: PageId::new(0),
            block: BlockId::new(9),
            added: 1,
            level: 2,
        };
        assert_eq!(missing, expected);
        assert_eq!(table.page(missing.id).err(), Some(missing));
        assert_eq!(table.unread(), Some(missing));
        assert!(!table.is_changed(missing.id));
        assert!(table.page_mut(missing.id).is_none());
        let elsewhere: MissingPage = MissingPage {
            block: BlockId::new(8),
            ..missing
        };
        let later: MissingPage = MissingPage {
            added: 2,
            ..missing
        };
        let test_cases: &[(MissingPage, bool)] =
            &[(missing, true), (elsewhere, false), (later, false)];
        for (page, is_missing) in test_cases {
            assert_eq!(table.is_missing(page), *is_missing, "page: {page:?}");
        }
        table.add_read(&missing, Page::default(), blocks(&[9, 10]));
        assert!(!table.is_missing(&missing));
        assert!(table.page(missing.id).is_ok() && table.unread().is_none());
        assert_eq!(table.blocks(missing.id), blocks(&[9, 10]));
    }

    #[test]
    fn a_page_is_picked_as_it_is_once_it_changes_and_is_saved() {
        let mut table: PageTable = PageTable::default();
        let page: PageId = add_read_page(&mut table, leaf(b"a"), 0);
        assert!(table.is_placed() && table.changed_pages(1).is_empty());
        table.touch(page);
        assert!(table.is_placed());
        assert_eq!(table.changed_pages(1), [page]);
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[page]), [true]);
        let time: u64 = table.clock();
        table.save_early(page, time, blocks(&[1]));
        assert!(table.is_placed() && table.changed_pages(1).is_empty());
        table.touch(page);
        assert_eq!(table.save(page, time, blocks(&[2])), blocks(&[1]));
        assert_eq!(table.changed_pages(1), [page]);
        let time: u64 = table.clock();
        assert_eq!(table.save(page, time, blocks(&[3])), blocks(&[2]));
        assert!(table.is_placed() && table.changed_pages(1).is_empty());
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[page]), [false]);
        assert!(table.is_placed());
    }

    #[test]
    fn a_changed_inner_page_is_picked_once_no_child_is_in_memory() {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(1), 0);
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let inner: PageId = add_read_page(&mut table, inner, 0);
        table.touch(inner);
        assert_eq!(table.changed_pages(usize::MAX), [inner]);
        table.add_read(&child, leaf(b"a"), blocks(&[1]));
        assert_eq!(table.changed_pages(usize::MAX), []);
        table.touch(child.id);
        assert_eq!(table.changed_pages(usize::MAX), [child.id]);
        let time: u64 = table.clock();
        table.save_early(child.id, time, blocks(&[2]));
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[inner, child.id]), [true, false]);
        assert_eq!(table.changed_pages(usize::MAX), [inner]);
        let time: u64 = table.clock();
        table.save_early(inner, time, blocks(&[3]));
        assert!(table.is_placed() && table.changed_pages(usize::MAX).is_empty());
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[inner]), [false]);
        assert!(table.is_placed());
    }

    /// Gets the pages in memory that the `is_picked` function picks, least recently used first.
    fn by_last_use(table: &PageTable, is_picked: impl Fn(&Slot) -> bool) -> Vec<PageId> {
        let slots = table.slots.iter().enumerate();
        let slots = slots.filter(|(_, slot)| slot.page.is_some() && is_picked(slot));
        let mut used: Vec<(u64, PageId)> = slots
            .map(|(index, slot)| (slot.used.load(Ordering::Relaxed), PageId::new(index)))
            .collect();
        used.sort_unstable_by_key(|(used, _)| *used);
        used.into_iter().map(|(_, id)| id).collect()
    }

    /// Gets the changed pages for the `excess` by a pass over every page.
    fn changed_pages_by_pass(table: &PageTable, excess: usize) -> Vec<PageId> {
        let is_in_memory = |child: &PageId| table.slots[child.index()].page.is_some();
        let is_written_early = |slot: &Slot| {
            let is_taken: bool = match &slot.page {
                Some(Page::Leaf(leaf)) => !leaf.entries().is_empty(),
                Some(Page::Inner(inner)) => !inner.children().iter().any(is_in_memory),
                None => false,
            };
            is_taken && slot.changed > slot.saved
        };
        let mut len: usize = 0;
        let pages = by_last_use(table, is_written_early).into_iter();
        let pages = pages.take_while(|id| {
            let is_short: bool = len < excess;
            len += table.slots[id.index()].len;
            is_short
        });
        pages.collect()
    }

    /// Checks which of the slots of the `table` have a page in memory, without a use of it.
    fn is_each_in_memory(table: &PageTable) -> Vec<bool> {
        table.slots.iter().map(|slot| slot.page.is_some()).collect()
    }

    /// Gets whether each page stays in memory at a drop to the `target`, by passes over every page.
    ///
    /// # Note
    /// - Each pass drops pages that could be dropped as it began, least recently used first.
    fn kept_by_pass(table: &PageTable, target: usize) -> Vec<bool> {
        let held: u64 = table.holds.keys().next().copied().unwrap_or(u64::MAX);
        let is_free =
            |slot: &Slot| slot.changed <= slot.saved && slot.used.load(Ordering::Relaxed) <= held;
        let unchanged: Vec<PageId> = by_last_use(table, is_free);
        let mut kept: Vec<bool> = is_each_in_memory(table);
        let mut len: usize = table.memory_len;
        while len > target {
            let has_child = |id: &PageId| match &table.slots[id.index()].page {
                Some(Page::Inner(inner)) => inner.children().iter().any(|id| kept[id.index()]),
                _ => false,
            };
            let droppable = unchanged
                .iter()
                .filter(|id| kept[id.index()] && !has_child(id));
            let droppable: Vec<PageId> = droppable.copied().collect();
            if droppable.is_empty() {
                break;
            }
            for id in droppable {
                if len > target {
                    kept[id.index()] = false;
                    len -= table.slots[id.index()].len + children_slots_len(table, id);
                }
            }
        }
        kept
    }

    /// Gets the number of bytes that the slots of the children of the page with the `id` count for.
    fn children_slots_len(table: &PageTable, id: PageId) -> usize {
        match &table.slots[id.index()].page {
            Some(Page::Inner(inner)) => inner.children().len() * Slot::LEN,
            _ => 0,
        }
    }

    /// Makes a leaf with a key of a random length. One leaf in four has no entries.
    fn random_leaf(random: &mut Random) -> Page {
        match random.next_below(4) {
            0 => Page::default(),
            _ => leaf(&vec![7; 1 + random.next_below(40)]),
        }
    }

    /// Makes an inner page of up to three new children of the `table`, which are yet to be read.
    fn random_inner(random: &mut Random, table: &mut PageTable) -> Page {
        let first: MissingPage = table.add_unread(BlockId::new(table.clock()), 0);
        let mut inner: InnerPage = InnerPage::new(first.id, 1);
        for _ in 0..random.next_below(3) {
            let child: MissingPage = table.add_unread(BlockId::new(table.clock()), 0);
            inner.insert(0, vec![(b"key".to_vec(), child.id)]);
        }
        Page::Inner(inner)
    }

    /// Makes a random change to the `table`, or to a random page of it.
    ///
    /// # Note
    /// - It adds a page, reads one that is yet to be read, or uses, changes, saves or removes one.
    /// - The `roots` are the leaves without a page above, which are the ones it removes.
    fn random_change(random: &mut Random, table: &mut PageTable, roots: &mut Vec<PageId>) {
        let id: PageId = PageId::new(random.next_below(table.slots.len().max(1)));
        let is_page: bool = id.index() < table.slots.len() && !table.free.contains(&id);
        let page: Option<Result<(), MissingPage>> = is_page.then(|| table.page(id).map(|_| ()));
        let time: u64 = table.clock().saturating_sub(random.next_below(3) as u64);
        match (random.next_below(8), page) {
            (0, _) => roots.push(table.add(random_leaf(random))),
            (1, _) => {
                let inner: Page = random_inner(random, table);
                let _: PageId = add_read_page(table, inner, time);
            }
            (_, Some(Err(missing))) if missing.level == 0 => {
                table.add_read(&missing, random_leaf(random), vec![missing.block]);
            }
            (_, Some(Err(missing))) => {
                let inner: Page = random_inner(random, table);
                table.add_read(&missing, inner, vec![missing.block]);
            }
            (2, Some(Ok(()))) => table.touch(id),
            (3, Some(Ok(()))) => {
                let old: Vec<BlockId> = table.save(id, time, blocks(&[time]));
                table.retire(old);
            }
            (4, Some(Ok(()))) => table.save_early(id, time, blocks(&[time])),
            (5, Some(Ok(()))) if roots.contains(&id) => {
                roots.retain(|root| *root != id);
                assert!(table.remove(id).is_some());
            }
            _ => {}
        }
    }

    #[test]
    fn picks_match_a_pass_over_every_page() {
        let mut random: Random = Random::new(7);
        let mut table: PageTable = PageTable::default();
        let (mut roots, mut holds): (Vec<PageId>, Vec<u64>) = Default::default();
        let (mut drops, mut leaves): (usize, usize) = (0, 0);
        for round in 0..3000 {
            random_change(&mut random, &mut table, &mut roots);
            assert!(table.is_placed(), "round: {round}");
            match random.next_below(12) {
                0 => {
                    holds.push(table.uses());
                    table.hold(table.uses());
                }
                1 | 2 if !holds.is_empty() => {
                    table.release(holds.swap_remove(random.next_below(holds.len())));
                }
                3 => {
                    let excess: usize = random.next_below(table.memory_len() + 2);
                    let picked: Vec<PageId> = table.changed_pages(excess);
                    assert_eq!(
                        picked,
                        changed_pages_by_pass(&table, excess),
                        "round: {round}"
                    );
                    leaves += picked.len();
                }
                4 => {
                    let target: usize = random.next_below(table.memory_len() + 1);
                    let before: Vec<bool> = is_each_in_memory(&table);
                    let kept: Vec<bool> = kept_by_pass(&table, target);
                    table.drop_pages(target);
                    assert_eq!(is_each_in_memory(&table), kept, "round: {round}");
                    drops += before.iter().zip(&kept).filter(|(a, b)| a != b).count();
                }
                _ => {}
            }
            assert!(table.is_placed(), "round: {round}");
            assert_eq!(table.memory_len(), table.pages_len(), "round: {round}");
        }
        assert!(drops > 1000 && leaves > 1000, "{drops} {leaves}");
    }
}
