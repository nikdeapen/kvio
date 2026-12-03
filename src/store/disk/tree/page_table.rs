use crate::disk::{BlockId, Page, PageId};
use std::mem;

/// The pages of a [Tree](crate::disk::Tree) by id, with where each one is in the file.
///
/// # Note
/// - The id of a removed page goes to a page added later.
/// - A page has changed unless the file has a copy of it as it is now.
/// - A clock counts the adds, changes and removes. Each page has the times of its own.
/// - A removed page's blocks are retired, and freed once a checkpoint without them is on disk.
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
    page: Page,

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
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page(&self, id: PageId) -> &Page {
        &self.slots[id.index()].page
    }

    /// Gets the page with the `id` to change it.
    ///
    /// # Note
    /// - It doesn't mark the page as changed. See [PageTable::touch].
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page_mut(&mut self, id: PageId) -> &mut Page {
        &mut self.slots[id.index()].page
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

    /// Gets the number of retired blocks.
    pub(crate) fn retired(&self) -> usize {
        self.retired.len()
    }

    /// Gets the blocks that the table holds: its pages' blocks, and the retired ones.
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
        self.add_slot(page, Vec::default(), false)
    }

    /// Adds the `page` whose copy in the file is in the `blocks`, and gives its id.
    pub(crate) fn add_saved(&mut self, page: Page, blocks: Vec<BlockId>) -> PageId {
        self.add_slot(page, blocks, true)
    }

    /// Adds the `page` with the `blocks` of its copy, and gives its id.
    fn add_slot(&mut self, page: Page, blocks: Vec<BlockId>, is_saved: bool) -> PageId {
        let time: u64 = self.tick();
        let saved: u64 = if is_saved { time } else { 0 };
        let slot: Slot = Slot {
            page,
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
    /// - If the table never had a page with the `id`.
    pub(crate) fn remove(&mut self, id: PageId) -> Page {
        let time: u64 = self.tick();
        let slot: Slot = mem::take(&mut self.slots[id.index()]);
        self.slots[id.index()].added = time;
        self.retired.extend(slot.blocks);
        self.free.push(id);
        slot.page
    }
}

impl PageTable {
    //! Saves

    /// Gives the page with the `id` the `blocks` of the copy of it from the `time`, once the copy's
    /// checkpoint is on disk.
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
        assert!(matches!(table.remove(ids[1]), Page::Leaf(_)));
        assert_eq!(table.len(), 2);
        let inner: Page = Page::Inner(InnerPage::new(ids[0]));
        assert_eq!(table.add(inner), ids[1]);
        assert!(matches!(table.page(ids[1]), Page::Inner(_)));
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
        let saved: PageId = table.add_saved(Page::default(), blocks(&[2]));
        let changed: PageId = table.add(Page::default());
        assert!(!table.is_changed(saved));
        let time: u64 = table.clock();
        table.remove(saved);
        table.remove(changed);
        assert_eq!(table.add(Page::default()), changed);
        assert_eq!(table.save(saved, time, blocks(&[7])), []);
        assert_eq!(table.save(changed, time, blocks(&[8])), []);
        assert!(table.is_changed(changed));
        assert_eq!(table.retired(), 3);
        assert_eq!(table.take_retired(2), blocks(&[2, 7]));
        assert_eq!(table.take_retired(1), blocks(&[8]));
    }
}
