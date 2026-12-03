use crate::disk::{BlockId, MissingPage, Page, PageId};
use std::mem;

/// The pages of a [Tree](crate::disk::Tree) by id, with where each one is in the file.
///
/// # Note
/// - The id of a removed page goes to a page added later.
/// - A page has changed unless the file has a copy of it as it is now.
/// - A clock counts the adds, changes and removes. Each page has the times of its own.
/// - A removed page's blocks are retired, and freed once a checkpoint without them is on disk.
/// - A page can be in the file and yet to be read. Then only its first block is known.
#[derive(Debug, Default)]
pub(crate) struct PageTable {
    slots: Vec<Slot>,

    /// The ids of the removed pages.
    free: Vec<PageId>,

    /// The time of the last add, change or remove.
    clock: u64,

    /// The blocks that no page has, which the file's checkpoint may still name.
    retired: Vec<BlockId>,
}

/// A page of a [PageTable], with its copy in the file.
#[derive(Debug, Default)]
struct Slot {
    /// The page, unless it's yet to be read from the file.
    page: Option<Page>,

    level: u8,

    /// The blocks of the page's copy in the file. A page that was never saved has none.
    blocks: Vec<BlockId>,

    /// The time the page was added, or removed if it was.
    added: u64,

    /// The time the page last changed.
    changed: u64,

    /// The time the page was as its copy in the file is.
    saved: u64,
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

    /// Gets the page with the `id` to change it, unless it's yet to be read from the file.
    ///
    /// # Note
    /// - It doesn't mark the page as changed. See [PageTable::touch].
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page_mut(&mut self, id: PageId) -> Option<&mut Page> {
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
    fn add_slot(&mut self, page: Option<Page>, level: u8, blocks: Vec<BlockId>) -> PageId {
        let time: u64 = self.tick();
        let saved: u64 = if blocks.is_empty() { 0 } else { time };
        let slot: Slot = Slot {
            page,
            level,
            blocks,
            added: time,
            changed: time,
            saved,
        };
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

    /// Marks the page with the `id` as changed.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn touch(&mut self, id: PageId) {
        self.slots[id.index()].changed = self.tick();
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
        self.retired.extend(slot.blocks);
        self.free.push(id);
        slot.page
    }

    /// Puts the `page` that was read from the `blocks` in the place of the `missing` page.
    ///
    /// # Panics
    /// - If the page isn't missing there now. See [PageTable::is_missing].
    pub(crate) fn add_read(&mut self, missing: &MissingPage, page: Page, blocks: Vec<BlockId>) {
        debug_assert!(self.is_missing(missing));

        let slot: &mut Slot = &mut self.slots[missing.id.index()];
        slot.page = Some(page);
        slot.blocks = blocks;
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
        mem::replace(&mut slot.blocks, blocks)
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
}
