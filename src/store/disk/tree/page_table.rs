use crate::disk::{BlockId, ChunkedVec, MissingPage, Page, PageId, PageSet};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::mem;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The pages of a [Tree](crate::disk::Tree) by id, with where each one is in the file.
///
/// # Note
/// - The id of a removed page goes to a page added later.
/// - A page has changed unless the file has a copy of it as it is now.
/// - A clock counts the adds, reads, changes and removes. Each page has the times of its own.
/// - A removed page's blocks are retired, and freed once a checkpoint without them is on disk.
/// - A page can be in the file and yet to be read. Then only its first block is known.
/// - Each page counts for bytes of memory: its slot, and the page itself while it's in memory.
/// - The slot is small, and has no more than a page that is yet to be read needs.
/// - A page that is as its copy can be dropped from memory. Then it's yet to be read again.
/// - A use of a page marks it with the clock's time, so pages used long ago are dropped first.
/// - It marks a page once in a time, so the tasks that read the pages write little that they share.
/// - The pages used at a time or later can be held, so they aren't dropped while held.
/// - The pages to drop are picked from the ones in memory that are as their copy.
/// - The table keeps those apart from the changed ones, so a pick looks at no other page.
/// - A pick looks at some of them, from where the last pick ended, and not at each one.
/// - It takes the leaves of those before inner pages, least recently used first.
/// - So a drop of a few pages takes a short time, and the upper levels of the tree stay.
/// - A pick that finds no page to drop isn't made again until a page may be one to drop.
/// - The slots stay where they are as the table grows, so an add never copies them.
#[derive(Debug, Default)]
pub(crate) struct PageTable {
    slots: ChunkedVec<Slot>,

    /// The ids of the removed pages.
    free: Vec<PageId>,

    /// The time of the last add, read, change, remove or drop.
    clock: u64,

    /// The blocks that no page has, which the file's checkpoint may still name.
    retired: Vec<BlockId>,

    /// The number of bytes that the pages count for. See [PageTable::memory_len].
    memory_len: usize,

    /// The pages that may have changed in memory since their lengths were counted.
    resized: Vec<PageId>,

    /// The times from which the pages used are held, each with its number of holds.
    holds: Mutex<BTreeMap<u64, usize>>,

    /// The pages in memory that are as their copy in the file.
    unchanged: PageSet,

    /// The changed pages in memory.
    changed: PageSet,

    /// The number of pages in the table that are yet to be read from the file.
    unread: usize,

    /// The pages to drop next, most recently used first, each with the time of its last use then.
    picks: Vec<(u64, PageId)>,

    /// The index of the id that the next pick of the pages to drop starts at.
    hand: usize,

    /// Whether the last pick found no page to drop, and no page became one to drop since.
    stuck: AtomicBool,

    /// The index of the id that the next pick of the pages to write early starts at.
    ///
    /// # Note
    /// - A pick moves it while the table is shared. Early writes take turns, so one does at a time.
    early_hand: AtomicUsize,

    /// Whether the last early pick found no page to write, and no page became eligible since.
    early_stuck: AtomicBool,
}

/// A page of a [PageTable], with its copy in the file.
#[derive(Debug, Default)]
struct Slot {
    page: SlotPage,

    /// The time the page was added, or removed or dropped from memory if it was since.
    added: u64,
}

/// The page of a [Slot].
#[derive(Debug, Default)]
enum SlotPage {
    /// No page. A page that is added later gets the slot.
    #[default]
    None,

    /// A page that is yet to be read from the file.
    Unread {
        /// The first block of the page's copy in the file.
        block: BlockId,

        level: u8,
    },

    /// A page in memory.
    InMemory(Box<InMemory>),
}

/// A page of a [PageTable] that is in memory, with its copy in the file.
#[derive(Debug)]
struct InMemory {
    page: Arc<Page>,

    /// The blocks of the page's copy in the file. A page that was never saved has none.
    blocks: Vec<BlockId>,

    /// The time the page last changed.
    changed: u64,

    /// The time the page was as its copy in the file is.
    saved: u64,

    /// The number of bytes that the page counted for when it was last counted.
    len: usize,

    /// The time the page was last used.
    used: AtomicU64,

    /// Whether the page is queued in [PageTable::resized].
    resized: bool,
}

impl Slot {
    //! Constants

    /// The number of bytes that the slot of a page counts for.
    const LEN: usize = mem::size_of::<Self>();
}

impl Slot {
    //! Properties

    /// Gets the page with what the table keeps for it, if it's in memory.
    fn memory(&self) -> Option<&InMemory> {
        match &self.page {
            SlotPage::InMemory(memory) => Some(memory),
            _ => None,
        }
    }

    /// Gets the page with what the table keeps for it, to change it, if it's in memory.
    fn memory_mut(&mut self) -> Option<&mut InMemory> {
        match &mut self.page {
            SlotPage::InMemory(memory) => Some(memory),
            _ => None,
        }
    }

    /// Gets the page, if it's in memory.
    fn page(&self) -> Option<&Page> {
        self.memory().map(|memory| memory.page.as_ref())
    }

    /// Gets the level of the page, even if it's yet to be read.
    fn level(&self) -> u8 {
        match &self.page {
            SlotPage::None => 0,
            SlotPage::Unread { level, .. } => *level,
            SlotPage::InMemory(memory) => memory.page.level(),
        }
    }

    /// Gets the blocks of the page's copy in the file. A page that is yet to be read has the first.
    fn blocks(&self) -> &[BlockId] {
        match &self.page {
            SlotPage::None => &[],
            SlotPage::Unread { block, .. } => slice::from_ref(block),
            SlotPage::InMemory(memory) => &memory.blocks,
        }
    }

    /// Checks whether the page changed since it was saved.
    fn is_changed(&self) -> bool {
        self.memory().is_some_and(InMemory::is_changed)
    }

    /// Gets the time the page was last used in memory.
    fn used(&self) -> u64 {
        self.memory().map_or(0, InMemory::used)
    }

    /// Gets the number of bytes that the slot counts for, with its page as it was last counted.
    fn counted_len(&self) -> usize {
        Self::LEN + self.memory().map_or(0, |memory| memory.len)
    }
}

impl InMemory {
    //! Constants

    /// The number of bytes that a page in memory counts for before its own, with its first block.
    const LEN: usize = mem::size_of::<Self>() + mem::size_of::<Page>() + mem::size_of::<BlockId>();
}

impl InMemory {
    //! Construction

    /// Creates the [InMemory] of the `page` with the `blocks` of its copy, as of the `time`.
    ///
    /// # Note
    /// - A page with blocks is as its copy is. A page without them has changed.
    /// - It counts as used at the `used` time.
    fn new(page: Page, blocks: Vec<BlockId>, time: u64, used: u64) -> Self {
        Self {
            len: Self::LEN + page.memory_len(),
            page: Arc::new(page),
            saved: if blocks.is_empty() { 0 } else { time },
            blocks,
            changed: time,
            used: AtomicU64::new(used),
            resized: false,
        }
    }
}

impl InMemory {
    //! Properties

    /// Checks whether the page changed since it was saved.
    fn is_changed(&self) -> bool {
        self.changed > self.saved
    }

    /// Gets the time the page was last used.
    fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }
}

impl InMemory {
    //! Uses

    /// Marks the page as used at the `time`.
    ///
    /// # Note
    /// - It writes nothing if the page was used at the time before.
    fn set_used(&self, time: u64) {
        if self.used.load(Ordering::Relaxed) != time {
            self.used.store(time, Ordering::Relaxed);
        }
    }
}

impl PageTable {
    //! Constants

    /// The number of pages that a pick of the pages to drop looks at.
    const PICK_WINDOW: usize = 1024;

    /// The part of the pages that can be dropped that a pick takes: one of this many.
    const PICK_PART: usize = 8;

    /// The number of pages that a pick of the pages to write early looks at, at least.
    const EARLY_WINDOW: usize = 1024;

    /// The part of the bytes looked at that a pick of pages to write early takes: one of this many.
    const EARLY_PART: usize = 8;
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
        match &slot.page {
            SlotPage::InMemory(memory) => {
                memory.set_used(self.clock);
                Ok(memory.page.as_ref())
            }
            SlotPage::Unread { block, level } => Err(MissingPage {
                id,
                block: *block,
                added: slot.added,
                level: *level,
                used: self.clock,
            }),
            SlotPage::None => panic!("no page has the id: {id:?}"),
        }
    }

    /// Gets the page with the `id` if it's in memory, without marking it as used.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn peek(&self, id: PageId) -> Option<&Page> {
        self.slots[id.index()].page()
    }

    /// Gets a shared handle to the page with the `id` if it's in memory, without marking it used.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn peek_arc(&self, id: PageId) -> Option<Arc<Page>> {
        self.slots[id.index()]
            .memory()
            .map(|memory| memory.page.clone())
    }

    /// Gets the page with the `id` to change it, unless it's yet to be read from the file.
    ///
    /// # Note
    /// - It doesn't mark the page as changed. See [PageTable::touch].
    /// - Its length is counted again at the next count. See [PageTable::count_lens].
    /// - If a checkpoint holds a shared handle to the page, it clones on write.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page_mut(&mut self, id: PageId) -> Option<&mut Page> {
        let memory: &mut InMemory = self.slots[id.index()].memory_mut()?;
        if !memory.resized {
            memory.resized = true;
            self.resized.push(id);
        }
        Some(Arc::make_mut(&mut memory.page))
    }

    /// Checks whether the `missing` page is still yet to be read, in the same place in the file.
    pub(crate) fn is_missing(&self, missing: &MissingPage) -> bool {
        let slot: &Slot = &self.slots[missing.id.index()];
        let is_unread: bool =
            matches!(&slot.page, SlotPage::Unread { block, .. } if *block == missing.block);
        is_unread && slot.added == missing.added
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
        self.slots[id.index()].level()
    }

    /// Checks whether the page with the `id` changed since it was saved.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn is_changed(&self, id: PageId) -> bool {
        self.slots[id.index()].is_changed()
    }

    /// Gets the blocks of the copy in the file of the page with the `id`.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn blocks(&self, id: PageId) -> &[BlockId] {
        self.slots[id.index()].blocks()
    }

    /// Gets the time of the last add, read, change, remove or drop.
    pub(crate) fn clock(&self) -> u64 {
        self.clock
    }

    /// Checks whether the last early pick found no page to write, and nothing changed since.
    pub(crate) fn is_early_stuck(&self) -> bool {
        self.early_stuck.load(Ordering::Relaxed)
    }

    /// Gets the retired blocks, oldest first.
    pub(crate) fn retired(&self) -> &[BlockId] {
        &self.retired
    }

    /// Gets the blocks that the table holds: its pages' blocks, and the retired ones.
    #[cfg(test)]
    pub(crate) fn held_blocks(&self) -> Vec<BlockId> {
        let pages = self.slots.iter().flat_map(|slot| slot.blocks().iter());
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
        let added: u64 = self.tick();
        let memory: InMemory = InMemory::new(page, Vec::default(), added, added);
        self.add_slot(SlotPage::InMemory(Box::new(memory)), added)
    }

    /// Adds the page at the `level` whose copy in the file starts at the `block`.
    ///
    /// # Note
    /// - It's yet to be read. It's given as the [MissingPage] to read.
    pub(crate) fn add_unread(&mut self, block: BlockId, level: u8) -> MissingPage {
        let added: u64 = self.tick();
        self.unread += 1;
        let id: PageId = self.add_slot(SlotPage::Unread { block, level }, added);
        MissingPage {
            id,
            block,
            added,
            level,
            used: added,
        }
    }

    /// Adds the slot of the `page`, which was `added` now, and gives its id.
    ///
    /// # Note
    /// - The slot counts from now on, until the page leaves the table.
    fn add_slot(&mut self, page: SlotPage, added: u64) -> PageId {
        let slot: Slot = Slot { page, added };
        self.memory_len += slot.counted_len();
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
        let memory: Option<&InMemory> = self.slots[id.index()].memory();
        let is_changed: Option<bool> = memory.map(InMemory::is_changed);
        self.unchanged.set(id, is_changed == Some(false));
        self.changed.set(id, is_changed == Some(true));
        // Only a page that leaves memory, or is as its copy now, lets a page be dropped.
        *self.stuck.get_mut() &= is_changed == Some(true);
        *self.early_stuck.get_mut() = false;
    }

    /// Marks the page with the `id` as changed.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`, or the page is yet to be read.
    pub(crate) fn touch(&mut self, id: PageId) {
        debug_assert!(self.slots[id.index()].memory().is_some());

        let time: u64 = self.tick();
        if let Some(memory) = self.slots[id.index()].memory_mut() {
            let was_changed: bool = memory.is_changed();
            memory.changed = time;
            if !was_changed {
                self.place(id);
            }
        }
        *self.early_stuck.get_mut() = false;
    }

    /// Removes the page with the `id`, and gives it.
    ///
    /// # Note
    /// - The blocks of its copy are retired.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`, or the page is yet to be read.
    pub(crate) fn remove(&mut self, id: PageId) -> Option<Page> {
        debug_assert!(self.slots[id.index()].memory().is_some());

        let time: u64 = self.tick();
        let slot: Slot = mem::take(&mut self.slots[id.index()]);
        if matches!(slot.page, SlotPage::Unread { .. }) {
            self.unread -= 1;
        }
        self.slots[id.index()].added = time;
        self.memory_len -= slot.counted_len();
        self.retired.extend(slot.blocks().iter().copied());
        self.free.push(id);
        self.place(id);
        match slot.page {
            SlotPage::InMemory(memory) => Some(Arc::unwrap_or_clone(memory.page)),
            _ => None,
        }
    }

    /// Puts the `page` that was read from the `blocks` in the place of the `missing` page.
    ///
    /// # Note
    /// - It counts as used now, at a time after the uses of the pages so far.
    ///
    /// # Panics
    /// - If the page isn't missing there now. See [PageTable::is_missing].
    pub(crate) fn add_read(&mut self, missing: &MissingPage, page: Page, blocks: Vec<BlockId>) {
        debug_assert!(self.is_missing(missing));

        let used: u64 = self.tick();
        let memory: InMemory = InMemory::new(page, blocks, missing.added, used);
        self.memory_len += memory.len;
        self.unread -= 1;
        self.slots[missing.id.index()].page = SlotPage::InMemory(Box::new(memory));
        self.place(missing.id);
    }
}

impl PageTable {
    //! Memory

    /// Checks whether any page in the table is yet to be read from the file.
    pub(crate) fn has_unread(&self) -> bool {
        self.unread > 0
    }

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
        let pages = self.slots.iter().filter_map(Slot::page);
        let pages = pages.map(|page| InMemory::LEN + page.memory_len());
        pages.sum::<usize>() + self.len() * Slot::LEN
    }

    /// Checks whether each page is among the pages that are as it is, and no other page is.
    #[cfg(test)]
    pub(crate) fn is_placed(&self) -> bool {
        let is_unchanged = |slot: &Slot| slot.memory().is_some() && !slot.is_changed();
        let is_changed = |slot: &Slot| slot.is_changed();
        let ids_of = |is_member: &dyn Fn(&Slot) -> bool| -> Vec<PageId> {
            let slots = self.slots.iter().enumerate();
            let members = slots.filter(|(_, slot)| is_member(slot));
            members.map(|(index, _)| PageId::new(index)).collect()
        };
        let unread: usize = self
            .slots
            .iter()
            .filter(|slot| matches!(slot.page, SlotPage::Unread { .. }))
            .count();
        self.unread == unread
            && self.unchanged.ids().eq(ids_of(&is_unchanged))
            && self.changed.ids().eq(ids_of(&is_changed))
    }

    /// Counts the lengths of the pages that may have changed since they were counted.
    pub(crate) fn count_lens(&mut self) {
        for id in mem::take(&mut self.resized) {
            if let Some(memory) = self.slots[id.index()].memory_mut() {
                memory.resized = false;
                let len: usize = InMemory::LEN + memory.page.memory_len();
                self.memory_len = self.memory_len - memory.len + len;
                memory.len = len;
            }
        }
    }

    /// Locks the holds.
    fn holds(&self) -> MutexGuard<'_, BTreeMap<u64, usize>> {
        self.holds.lock().expect("page holds lock poisoned")
    }

    /// Gets the earliest held use time, or `u64::MAX` if no pages are held.
    fn held_time(&mut self) -> u64 {
        self.holds
            .get_mut()
            .expect("page holds lock poisoned")
            .keys()
            .next()
            .copied()
            .unwrap_or(u64::MAX)
    }

    /// Holds the pages used at the `time` or later, until the hold is released.
    pub(crate) fn hold(&self, time: u64) {
        *self.holds().entry(time).or_default() += 1;
    }

    /// Poisons the holds lock for tests.
    #[cfg(test)]
    pub(crate) fn poison_holds(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = self.holds();
            panic!("poison holds");
        }));
    }

    /// Releases a hold of the pages used at the `time` or later.
    ///
    /// # Note
    /// - Returns `false` if the holds lock is poisoned.
    ///
    /// # Panics
    /// - If there is no such hold.
    pub(crate) fn release(&self, time: u64) -> bool {
        let Ok(mut holds) = self.holds.lock() else {
            return false;
        };
        debug_assert!(holds.contains_key(&time));

        if let Some(count) = holds.get_mut(&time) {
            *count -= 1;
            if *count == 0 {
                holds.remove(&time);
            }
        }
        self.stuck.store(false, Ordering::Release);
        true
    }

    /// Drops pages from memory until they count for the `target` number of bytes or fewer.
    ///
    /// # Note
    /// - It drops only pages that are as their copy in the file is. Each is yet to be read then.
    /// - It leaves the held pages, and inner pages with children in memory.
    /// - A dropped inner page's children leave the table, so their slots count no more.
    /// - It drops the picked pages, and picks more once they run out. See [PageTable::pick].
    /// - It looks at no page while none can be dropped, once a pick found none.
    pub(crate) fn drop_pages(&mut self, target: usize) {
        self.drop_picks(target, Self::PICK_WINDOW);
    }

    /// Drops pages as [PageTable::drop_pages] does, with picks that look at `window` pages each.
    ///
    /// # Panics
    /// - If the `window` is zero.
    fn drop_picks(&mut self, target: usize, window: usize) {
        debug_assert!(window > 0);

        let held: u64 = self.held_time();
        while self.memory_len > target && !*self.stuck.get_mut() {
            match self.picks.pop() {
                Some((used, id)) if self.is_droppable(id, used, held) => self.drop_page(id),
                Some(_) => {}
                None => self.pick(window, held),
            }
        }
    }

    /// Picks the pages to drop next, if any page can be dropped.
    ///
    /// # Note
    /// - It looks at `window` of the pages in memory that are as their copy.
    /// - It starts where the last pick ended. After the last page it goes on from the first one.
    /// - It takes one in a few of those that can be dropped. Lower levels go first, so leaves do.
    /// - Within a level, the least recently used go first.
    /// - So a few pages are dropped least recently used first, and many are so by the window.
    /// - Of the pages used at one time, the ones with the lower ids go first.
    fn pick(&mut self, window: usize, held: u64) {
        let (mut picks, hand): (Vec<(u64, PageId)>, usize) = self.droppable(window, held);
        let level = |id: &PageId| self.slots[id.index()].level();
        picks.sort_unstable_by_key(|(used, id)| Reverse((level(id), *used, id.index())));
        let count: usize = picks.len().div_ceil(Self::PICK_PART);
        self.picks = picks.split_off(picks.len() - count);
        self.hand = hand;
        *self.stuck.get_mut() = self.picks.is_empty();
    }

    /// Gets the next pages that can be dropped, each with the time of its last use.
    ///
    /// # Note
    /// - It looks at `window` of the pages in memory that are as their copy. See [PageTable::pick].
    /// - It looks at as many again while none of them can be dropped, until it looked at each one.
    /// - It also gives the index of the id after the last page it looked at.
    fn droppable(&self, window: usize, held: u64) -> (Vec<(u64, PageId)>, usize) {
        let mut droppable: Vec<(u64, PageId)> = Vec::default();
        let mut hand: usize = self.hand;
        for (count, id) in self.unchanged.ids_around(self.hand).enumerate() {
            if count % window == 0 && !droppable.is_empty() {
                break;
            }
            hand = id.index() + 1;
            let used: u64 = self.slots[id.index()].used();
            if self.is_droppable(id, used, held) {
                droppable.push((used, id));
            }
        }
        (droppable, hand)
    }

    /// Checks whether the page with the `id` can be dropped, and was last used at the `used` time.
    ///
    /// # Note
    /// - It can be if it's in memory as its copy is, with no child in memory, and it isn't held.
    fn is_droppable(&self, id: PageId, used: u64, held: u64) -> bool {
        let memory: Option<&InMemory> = self.slots[id.index()].memory();
        let is_unused = |memory: &InMemory| !memory.is_changed() && memory.used() == used;
        memory.is_some_and(is_unused) && used < held && !self.has_child_in_memory(id)
    }

    /// Checks whether the page with the `id` is an inner page with a child in memory.
    fn has_child_in_memory(&self, id: PageId) -> bool {
        let is_in_memory = |child: &PageId| self.slots[child.index()].memory().is_some();
        match self.slots[id.index()].page() {
            Some(Page::Inner(inner)) => inner.children().iter().any(is_in_memory),
            _ => false,
        }
    }

    /// Gets changed pages that count for the `excess` number of bytes, least recently used first.
    ///
    /// # Note
    /// - It gives pages that can be dropped once written. See [PageTable::is_written_early].
    /// - It gives fewer if those pages count for fewer bytes.
    /// - It looks at a window of the changed pages, not at each one. See [PageTable::early_window].
    /// - So a few pages are taken least recently used first, and many are so by the window.
    /// - Of the pages used at one time, the ones with the lower ids come first.
    pub(crate) fn changed_pages(&self, excess: usize) -> Vec<PageId> {
        self.changed_picks(excess, Self::EARLY_WINDOW)
    }

    /// Gets changed pages as [PageTable::changed_pages] does, with a window of `window` or more.
    fn changed_picks(&self, excess: usize, window: usize) -> Vec<PageId> {
        let bytes: usize = excess.saturating_mul(Self::EARLY_PART);
        let mut pages: Vec<(u64, PageId)> = self.early_window(bytes, window);
        pages.sort_unstable_by_key(|(used, id)| (*used, id.index()));
        let mut len: usize = 0;
        let taken = pages.into_iter().take_while(|(_, id)| {
            let is_short: bool = len < excess;
            len += self.slots[id.index()].counted_len() - Slot::LEN;
            is_short
        });
        taken.map(|(_, id)| id).collect()
    }

    /// Gets changed pages that an early write can take, each with the time of its last use.
    ///
    /// # Note
    /// - It starts where the last window ended. After the last page it goes on from the first one.
    /// - It stops once it has at least `window` pages, and they count for at least the `bytes`.
    /// - So a window of a large cache is a part of the changed pages, not each of them.
    fn early_window(&self, bytes: usize, window: usize) -> Vec<(u64, PageId)> {
        if self.early_stuck.load(Ordering::Relaxed) {
            return Vec::default();
        }
        let start: usize = self.early_hand.load(Ordering::Relaxed);
        let mut hand: usize = start;
        let mut pages: Vec<(u64, PageId)> = Vec::default();
        let mut len: usize = 0;
        for id in self.changed.ids_around(start) {
            if pages.len() >= window && len >= bytes {
                break;
            }
            hand = id.index() + 1;
            if self.is_written_early(id) {
                let slot: &Slot = &self.slots[id.index()];
                len += slot.counted_len() - Slot::LEN;
                pages.push((slot.used(), id));
            }
        }
        if pages.is_empty() {
            self.early_stuck.store(true, Ordering::Relaxed);
        }
        self.early_hand.store(hand, Ordering::Relaxed);
        pages
    }

    /// Checks whether an early write takes the page with the `id`, if it changed.
    ///
    /// # Note
    /// - It takes a leaf, unless the leaf has no entries.
    /// - It takes an inner page once no child of it is in memory, so each child is as its copy.
    fn is_written_early(&self, id: PageId) -> bool {
        match self.slots[id.index()].page() {
            Some(Page::Leaf(leaf)) => !leaf.entries().is_empty(),
            Some(Page::Inner(_)) => !self.has_child_in_memory(id),
            None => false,
        }
    }

    /// Drops the page with the `id` from memory. Then it's yet to be read from its copy.
    ///
    /// # Note
    /// - An inner page's children are yet to be read. They leave the table, as its copy has them.
    ///
    /// # Panics
    /// - If the page isn't in memory, or it has no copy.
    fn drop_page(&mut self, id: PageId) {
        let time: u64 = self.tick();
        let slot: &mut Slot = &mut self.slots[id.index()];
        let unread: SlotPage = SlotPage::Unread {
            block: slot.blocks()[0],
            level: slot.level(),
        };
        let SlotPage::InMemory(memory) = mem::replace(&mut slot.page, unread) else {
            panic!("the page isn't in memory: {id:?}");
        };
        slot.added = time;
        self.unread += 1;
        self.memory_len -= memory.len;
        self.place(id);
        if let Page::Inner(inner) = memory.page.as_ref() {
            for child in inner.children() {
                self.free_slot(*child);
            }
        }
    }

    /// Frees the slot of the page with the `id`, which is yet to be read. Its blocks stay as is.
    fn free_slot(&mut self, id: PageId) {
        debug_assert!(self.slots[id.index()].memory().is_none());

        if matches!(self.slots[id.index()].page, SlotPage::Unread { .. }) {
            self.unread -= 1;
        }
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
        let is_since: bool = slot.added > time;
        let Some(memory) = slot.memory_mut().filter(|_| !is_since) else {
            self.retired.extend(blocks);
            return Vec::default();
        };
        memory.saved = time;
        let old: Vec<BlockId> = mem::replace(&mut memory.blocks, blocks);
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
        let is_since: bool = slot.added > time;
        let memory: Option<&mut InMemory> = slot.memory_mut();
        let Some(memory) = memory.filter(|memory| !is_since && memory.changed <= time) else {
            self.retired.extend(blocks);
            return;
        };
        memory.saved = time;
        let old: Vec<BlockId> = mem::replace(&mut memory.blocks, blocks);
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

    /// Gets the number of bytes that the `page` counts for in memory, without its slot.
    fn memory_len(page: &Page) -> usize {
        InMemory::LEN + page.memory_len()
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
        let (len, slots): (usize, usize) = (memory_len(&leaf(b"a")), 4 * Slot::LEN);
        assert_eq!(table.memory_len(), slots + 4 * len);
        table.tick();
        assert_eq!(in_memory(&table, &[ids[0], ids[2]]), [true, true]);
        table.drop_pages(slots + 2 * len);
        assert_eq!(in_memory(&table, &ids), [true, false, true, false]);
        assert_eq!(table.memory_len(), slots + 2 * len);
    }

    #[test]
    fn pages_used_at_one_time_are_dropped_in_the_order_of_their_ids() {
        let mut table: PageTable = PageTable::default();
        let ids: Vec<PageId> = (0..4)
            .map(|index| add_read_page(&mut table, leaf(b"a"), index))
            .collect();
        assert_eq!(in_memory(&table, &[ids[3], ids[1], ids[2]]), [true; 3]);
        let (all, each): (usize, usize) = (table.memory_len(), memory_len(&leaf(b"a")));
        let test_cases: [(usize, [bool; 4]); 3] = [
            (1, [false, true, true, true]),
            (2, [false, false, true, true]),
            (3, [false, false, false, true]),
        ];
        for (dropped, expected) in test_cases {
            table.drop_pages(all - dropped * each);
            assert_eq!(is_each_in_memory(&table), expected, "dropped: {dropped}");
        }
    }

    #[test]
    fn a_read_page_is_used_after_the_pages_used_before_it() {
        let mut table: PageTable = PageTable::default();
        let missing: MissingPage = table.add_unread(BlockId::new(0), 0);
        let before: PageId = add_read_page(&mut table, leaf(b"a"), 1);
        assert_eq!(in_memory(&table, &[before]), [true]);
        table.add_read(&missing, leaf(b"b"), blocks(&[0]));
        table.drop_pages(table.memory_len() - 1);
        assert_eq!(is_each_in_memory(&table), [true, false]);
    }

    #[test]
    fn a_pick_looks_at_a_window_of_the_pages() {
        let mut table: PageTable = PageTable::default();
        let ids: Vec<PageId> = (0..12)
            .map(|index| add_read_page(&mut table, leaf(b"a"), index))
            .collect();
        for index in [2, 0, 3, 1] {
            table.tick();
            assert!(table.page(ids[index]).is_ok());
        }
        // The first window has the first four pages, then each next one has the next four.
        // The last one has the first four that are left: the pages 0, 1, 3 and 5.
        let drops: [usize; 4] = [2, 4, 8, 5];
        let mut expected: Vec<bool> = vec![true; 12];
        for dropped in drops {
            table.drop_picks(table.memory_len() - 1, 4);
            expected[dropped] = false;
            assert_eq!(is_each_in_memory(&table), expected, "dropped: {dropped}");
        }
        let len: usize = memory_len(&leaf(b"a"));
        assert_eq!(table.memory_len(), 12 * Slot::LEN + 8 * len);
    }

    #[test]
    fn a_pick_takes_a_part_of_the_pages_it_looks_at() {
        let mut table: PageTable = PageTable::default();
        let ids: Vec<PageId> = (0..20)
            .map(|index| add_read_page(&mut table, leaf(b"a"), index))
            .collect();
        let len: usize = memory_len(&leaf(b"a"));
        // The pick looks at the pages 0 to 15, and takes the pages 0 and 1.
        table.drop_picks(table.memory_len() - 1, 16);
        assert_eq!(table.picks.len(), 1);
        assert!(table.page(ids[1]).is_ok());
        // The page 1 is used since it was picked, so it stays.
        // The next pick looks at the pages 16 to 19 and 1 to 12, and takes the pages 2 and 3.
        table.drop_picks(table.memory_len() - 2 * len, 16);
        let mut expected: Vec<bool> = vec![true; 20];
        for dropped in [0, 2, 3] {
            expected[dropped] = false;
        }
        assert_eq!(is_each_in_memory(&table), expected);
        assert_eq!((table.picks.len(), table.hand), (0, 13));
    }

    #[test]
    fn a_picked_page_stays_once_it_changes() {
        let mut table: PageTable = PageTable::default();
        let ids: Vec<PageId> = (0..16)
            .map(|index| add_read_page(&mut table, leaf(b"a"), index))
            .collect();
        table.drop_picks(table.memory_len() - 1, 16);
        assert_eq!(table.picks.len(), 1);
        table.touch(ids[1]);
        table.drop_picks(0, 16);
        let mut expected: Vec<bool> = vec![false; 16];
        expected[1] = true;
        assert_eq!(is_each_in_memory(&table), expected);
        assert!(table.is_placed());
    }

    /// Makes a table where no page can be dropped, with its leaves, inner page and unread page.
    ///
    /// # Note
    /// - The first leaf is the inner page's child, and has changed. The pages are held.
    /// - A drop found no page to drop.
    fn stuck_table() -> (PageTable, [PageId; 3], MissingPage) {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(1), 0);
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let inner: PageId = add_read_page(&mut table, inner, 0);
        table.add_read(&child, leaf(b"a"), blocks(&[1]));
        table.touch(child.id);
        let unread: MissingPage = table.add_unread(BlockId::new(2), 0);
        let other: PageId = add_read_page(&mut table, leaf(b"c"), 3);
        table.hold(0);
        table.drop_pages(0);
        assert!(table.stuck.load(Ordering::Relaxed));
        (table, [child.id, inner, other], unread)
    }

    #[test]
    fn a_pick_that_finds_no_page_is_made_again_once_a_page_may_be_dropped() {
        type Change = fn(&mut PageTable, [PageId; 3], MissingPage);
        let test_cases: &[(&str, Change, bool)] = &[
            ("none", |_, _, _| {}, true),
            ("touch", |table, [_, inner, _], _| table.touch(inner), true),
            (
                "add",
                |table, _, _| assert!(table.add(leaf(b"b")).index() > 0),
                true,
            ),
            ("hold", |table, _, _| table.hold(5), true),
            (
                "release",
                |table, _, _| {
                    let _ = table.release(0);
                },
                false,
            ),
            (
                "remove",
                |table, [child, _, _], _| assert!(table.remove(child).is_some()),
                false,
            ),
            (
                "read",
                |table, _, unread| table.add_read(&unread, leaf(b"b"), blocks(&[2])),
                false,
            ),
            (
                "save",
                |table, [child, _, _], _| {
                    assert_eq!(table.save(child, table.clock(), blocks(&[4])), blocks(&[1]));
                },
                false,
            ),
            (
                "save early",
                |table, [child, _, _], _| table.save_early(child, table.clock(), blocks(&[4])),
                false,
            ),
        ];
        for (name, change, is_stuck) in test_cases {
            let (mut table, pages, unread): (PageTable, [PageId; 3], MissingPage) = stuck_table();
            change(&mut table, pages, unread);
            assert_eq!(
                table.stuck.load(Ordering::Relaxed),
                *is_stuck,
                "change: {name}"
            );
        }
    }

    #[test]
    fn a_drop_looks_at_no_page_while_none_can_be_dropped() {
        let (mut table, [_, _, other], _): (PageTable, [PageId; 3], MissingPage) = stuck_table();
        let hand: usize = table.hand;
        assert_eq!(hand, other.index() + 1);
        // A pick from the hand around would end at the inner page, the one that is as its copy.
        table.touch(other);
        table.drop_pages(0);
        assert_eq!(
            (table.stuck.load(Ordering::Relaxed), table.hand),
            (true, hand)
        );
    }

    #[test]
    fn a_drop_after_a_pick_that_found_no_page_drops_the_pages_that_can_be_since() {
        let (mut table, [child, inner, other], unread): (PageTable, [PageId; 3], MissingPage) =
            stuck_table();
        table.release(0);
        table.drop_pages(0);
        assert_eq!(
            in_memory(&table, &[child, inner, other]),
            [true, true, false]
        );
        assert!(table.stuck.load(Ordering::Relaxed));
        table.save_early(child, table.clock(), blocks(&[4]));
        table.drop_pages(0);
        assert_eq!(is_each_in_memory(&table), [false; 4]);
        assert_eq!(table.free, [child]);
        assert_eq!(table.memory_len(), 3 * Slot::LEN);
        assert!(
            table.stuck.load(Ordering::Relaxed)
                && table.page(inner).is_err()
                && table.is_missing(&unread)
        );
        assert!(table.is_placed());
    }

    #[test]
    fn held_and_changed_pages_stay() {
        let mut table: PageTable = PageTable::default();
        let old: PageId = add_read_page(&mut table, leaf(b"a"), 0);
        let used: PageId = add_read_page(&mut table, leaf(b"d"), 2);
        let time: u64 = table.tick();
        table.hold(time);
        assert_eq!(in_memory(&table, &[used]), [true]);
        let held: PageId = add_read_page(&mut table, leaf(b"b"), 1);
        let changed: PageId = table.add(leaf(b"c"));
        table.drop_pages(0);
        assert_eq!(
            in_memory(&table, &[old, used, held, changed]),
            [false, true, true, true]
        );
        table.release(time);
        table.drop_pages(0);
        assert_eq!(
            in_memory(&table, &[old, used, held, changed]),
            [false, false, false, true]
        );
    }

    #[test]
    fn a_hold_from_the_time_of_a_missing_page_keeps_the_pages_used_before_it() {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(5), 0);
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let inner: PageId = add_read_page(&mut table, inner, 4);
        let _: u64 = table.tick();
        assert!(table.page(inner).is_ok());
        let missing: MissingPage = table.page(child.id).unwrap_err();
        assert_eq!(missing.used, table.clock());
        table.hold(missing.used);
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[inner]), [true]);
    }

    #[test]
    fn leaves_are_dropped_before_inner_pages_used_longer_ago() {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(1), 0);
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let inner: PageId = add_read_page(&mut table, inner, 0);
        table.tick();
        let leaf: PageId = add_read_page(&mut table, leaf(b"a"), 2);
        table.drop_pages(table.memory_len() - 1);
        assert_eq!(in_memory(&table, &[inner, leaf]), [true, false]);
        table.drop_pages(0);
        assert_eq!(in_memory(&table, &[inner, leaf]), [false, false]);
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
        let inner: Page = Page::Inner(InnerPage::new(child.id, 1));
        let with_inner: usize = 2 * Slot::LEN + memory_len(&inner);
        let inner: PageId = add_read_page(&mut table, inner, 0);
        assert_eq!(table.memory_len(), with_inner);
        table.add_read(&child, leaf(b"a"), blocks(&[1]));
        assert_eq!(table.memory_len(), with_inner + memory_len(&leaf(b"a")));
        table.drop_pages(with_inner);
        assert_eq!(in_memory(&table, &[inner]), [true]);
        assert_eq!(table.memory_len(), with_inner);
        table.drop_pages(0);
        assert_eq!((table.memory_len(), table.len()), (Slot::LEN, 1));
        assert_eq!(table.memory_len(), table.pages_len());
    }

    #[test]
    fn the_slot_of_an_unread_page_is_small() {
        let mut table: PageTable = PageTable::default();
        let child: MissingPage = table.add_unread(BlockId::new(7), 3);
        assert_eq!(table.memory_len(), 3 * mem::size_of::<u64>());
        assert_eq!(table.blocks(child.id), blocks(&[7]));
        assert_eq!(table.level(child.id), 3);
        let inner: Page = Page::Inner(InnerPage::new(child.id, 4));
        let inner: PageId = add_read_page(&mut table, inner, 2);
        table.drop_pages(0);
        assert_eq!((table.memory_len(), table.len()), (Slot::LEN, 1));
        let expected: MissingPage = MissingPage {
            id: inner,
            block: BlockId::new(2),
            added: table.clock() - 1,
            level: 4,
            used: table.clock(),
        };
        assert_eq!(table.page(inner).err(), Some(expected));
        assert_eq!(table.blocks(inner), blocks(&[2]));
        assert_eq!(table.level(inner), 4);
    }

    #[test]
    fn a_removed_page_counts_no_more() {
        let mut table: PageTable = PageTable::default();
        let page: PageId = table.add(leaf(b"a"));
        assert_eq!(table.memory_len(), Slot::LEN + memory_len(&leaf(b"a")));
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
        assert_eq!(table.memory_len(), Slot::LEN + InMemory::LEN + len);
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
        let len: usize = memory_len(&leaf(b"a"));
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
    fn a_pick_of_changed_pages_starts_where_the_last_window_ended() {
        let mut table: PageTable = PageTable::default();
        let leaves: Vec<PageId> = (0..6).map(|_| table.add(leaf(b"a"))).collect();
        for expected in [leaves[0], leaves[2], leaves[4], leaves[0]] {
            assert_eq!(table.changed_picks(1, 2), [expected]);
        }
        assert!(table.page(leaves[2]).is_ok());
        assert_eq!(table.changed_picks(1, 4), [leaves[3]]);
        assert_eq!(table.changed_picks(1, 2), [leaves[0]]);
    }

    #[test]
    fn a_new_page_is_used_at_the_time_it_is_added() {
        let mut table: PageTable = PageTable::default();
        let first: PageId = table.add(leaf(b"a"));
        let older: PageId = table.add(leaf(b"b"));
        assert!(table.remove(first).is_some());
        let newer: PageId = table.add(leaf(b"c"));
        assert_eq!(newer, first);
        assert_eq!(table.changed_pages(usize::MAX), [older, newer]);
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
            used: 1,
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

    /// Gets the changed pages for the `excess` by a pass over every page, from a `window` of them.
    ///
    /// # Note
    /// - It also gives where the next window starts.
    fn changed_pages_by_pass(
        table: &PageTable,
        excess: usize,
        window: usize,
    ) -> (Vec<PageId>, usize) {
        let (mut pages, hand): (Vec<(u64, PageId)>, usize) =
            early_window_by_pass(table, excess.saturating_mul(PageTable::EARLY_PART), window);
        pages.sort_unstable_by_key(|(used, id)| (*used, id.index()));
        let mut len: usize = 0;
        let pages = pages.into_iter().take_while(|(_, id)| {
            let is_short: bool = len < excess;
            len += table.slots[id.index()].counted_len() - Slot::LEN;
            is_short
        });
        (pages.map(|(_, id)| id).collect(), hand)
    }

    /// Gets a window of changed pages as [PageTable::early_window] does, by a pass over each page.
    ///
    /// # Note
    /// - It also gives where the next window starts.
    fn early_window_by_pass(
        table: &PageTable,
        bytes: usize,
        window: usize,
    ) -> (Vec<(u64, PageId)>, usize) {
        let is_in_memory = |child: &PageId| table.slots[child.index()].memory().is_some();
        let is_written_early = |slot: &Slot| match slot.page() {
            Some(Page::Leaf(leaf)) => !leaf.entries().is_empty(),
            Some(Page::Inner(inner)) => !inner.children().iter().any(is_in_memory),
            None => false,
        };
        let start: usize = table.early_hand.load(Ordering::Relaxed);
        let ids = (start..table.slots.len()).chain(0..start);
        let mut hand: usize = start;
        let mut pages: Vec<(u64, PageId)> = Vec::default();
        let mut len: usize = 0;
        for index in ids.filter(|index| table.slots[*index].is_changed()) {
            if pages.len() >= window && len >= bytes {
                break;
            }
            hand = index + 1;
            let slot: &Slot = &table.slots[index];
            if is_written_early(slot) {
                len += slot.counted_len() - Slot::LEN;
                pages.push((slot.used(), PageId::new(index)));
            }
        }
        (pages, hand)
    }

    /// Checks which of the slots of the `table` have a page in memory, without a use of it.
    fn is_each_in_memory(table: &PageTable) -> Vec<bool> {
        table
            .slots
            .iter()
            .map(|slot| slot.memory().is_some())
            .collect()
    }

    /// Checks whether a pass over every page finds that the page with the `id` can be dropped.
    ///
    /// # Note
    /// - The `kept` pages are the ones in memory.
    fn is_droppable_by_pass(table: &PageTable, kept: &[bool], id: PageId) -> bool {
        let held: u64 = table.holds().keys().next().copied().unwrap_or(u64::MAX);
        let slot: &Slot = &table.slots[id.index()];
        let has_child: bool = match slot.page() {
            Some(Page::Inner(inner)) => inner.children().iter().any(|id| kept[id.index()]),
            _ => false,
        };
        kept[id.index()] && !slot.is_changed() && slot.used() < held && !has_child
    }

    /// Picks the pages to drop next as [PageTable::pick] does, by a pass over every page.
    ///
    /// # Note
    /// - The `kept` pages are the ones in memory. The pick starts at the `hand`.
    /// - It gives the picks, and where the next pick starts.
    fn picks_by_pass(
        table: &PageTable,
        kept: &[bool],
        hand: usize,
        window: usize,
    ) -> (Vec<(u64, PageId)>, usize) {
        let start: usize = hand.min(kept.len());
        let ids = (start..kept.len()).chain(0..start).map(PageId::new);
        let is_as_copy = |id: &PageId| kept[id.index()] && !table.slots[id.index()].is_changed();
        let (mut picks, mut end): (Vec<(u64, PageId)>, usize) = (Vec::default(), hand);
        for (count, id) in ids.filter(is_as_copy).enumerate() {
            if count % window == 0 && !picks.is_empty() {
                break;
            }
            end = id.index() + 1;
            if is_droppable_by_pass(table, kept, id) {
                picks.push((table.slots[id.index()].used(), id));
            }
        }
        let level = |id: &PageId| table.slots[id.index()].level();
        picks.sort_unstable_by_key(|(used, id)| (level(id), *used, id.index()));
        picks.truncate(picks.len().div_ceil(PageTable::PICK_PART));
        picks.reverse();
        (picks, end)
    }

    /// Gets whether each page stays in memory at a drop to the `target`, by passes over every page.
    ///
    /// # Note
    /// - Each pick looks at `window` pages. It also gives where the pick after the drop starts.
    fn kept_by_pass(table: &PageTable, target: usize, window: usize) -> (Vec<bool>, usize) {
        let mut kept: Vec<bool> = is_each_in_memory(table);
        let (mut picks, mut hand): (Vec<(u64, PageId)>, usize) = (table.picks.clone(), table.hand);
        if table.stuck.load(Ordering::Relaxed) {
            let ids = (0..kept.len()).map(PageId::new);
            let droppable: Vec<PageId> = ids
                .filter(|id| is_droppable_by_pass(table, &kept, *id))
                .collect();
            assert_eq!(droppable, [], "the table is stuck");
            return (kept, hand);
        }
        let mut len: usize = table.memory_len;
        while len > target {
            if picks.is_empty() {
                (picks, hand) = picks_by_pass(table, &kept, hand, window);
            }
            let Some((used, id)) = picks.pop() else {
                break;
            };
            let slot: &Slot = &table.slots[id.index()];
            if is_droppable_by_pass(table, &kept, id) && slot.used() == used {
                kept[id.index()] = false;
                len -= slot.counted_len() - Slot::LEN + children_slots_len(table, id);
            }
        }
        (kept, hand)
    }

    /// Gets the number of bytes that the slots of the children of the page with the `id` count for.
    fn children_slots_len(table: &PageTable, id: PageId) -> usize {
        match table.slots[id.index()].page() {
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
                    holds.push(table.clock());
                    table.hold(table.clock());
                }
                1 | 2 if !holds.is_empty() => {
                    table.release(holds.swap_remove(random.next_below(holds.len())));
                }
                3 => {
                    let excess: usize = random.next_below(table.memory_len() + 2);
                    let window: usize = 1 + random.next_below(40);
                    let (expected, hand): (Vec<PageId>, usize) =
                        changed_pages_by_pass(&table, excess, window);
                    let picked: Vec<PageId> = table.changed_picks(excess, window);
                    assert_eq!(picked, expected, "round: {round}");
                    let next: usize = table.early_hand.load(Ordering::Relaxed);
                    assert_eq!(next, hand, "round: {round}");
                    leaves += picked.len();
                }
                4 => {
                    let target: usize = random.next_below(table.memory_len() + 1);
                    let window: usize = 1 + random.next_below(40);
                    let before: Vec<bool> = is_each_in_memory(&table);
                    let (kept, hand): (Vec<bool>, usize) = kept_by_pass(&table, target, window);
                    table.drop_picks(target, window);
                    assert_eq!(is_each_in_memory(&table), kept, "round: {round}");
                    assert_eq!(table.hand, hand, "round: {round}");
                    drops += before.iter().zip(&kept).filter(|(a, b)| a != b).count();
                }
                _ => {}
            }
            assert!(table.is_placed(), "round: {round}");
            assert_eq!(table.memory_len(), table.pages_len(), "round: {round}");
        }
        assert!(drops > 1000 && leaves > 1000, "{drops} {leaves}");
    }

    #[test]
    fn early_write_tracks_stuck_state() {
        let mut table: PageTable = PageTable::default();
        let empty: PageId = table.add(Page::Leaf(LeafPage::default()));
        assert!(!table.is_early_stuck());
        assert!(table.changed_pages(1024).is_empty());
        assert!(table.is_early_stuck());
        assert!(table.changed_pages(1024).is_empty());
        if let Some(Page::Leaf(leaf)) = table.page_mut(empty) {
            assert!(leaf.write(b"a", 1, Some(b"1".to_vec()), 1, &mut Vec::default()));
        }
        table.touch(empty);
        assert!(!table.is_early_stuck());
        assert_eq!(table.changed_pages(1024), [empty]);
        assert!(!table.is_early_stuck());
    }

    #[test]
    fn page_mut_deduplicates_resized() {
        let mut table: PageTable = PageTable::default();
        let id: PageId = table.add(Page::Leaf(LeafPage::default()));
        for _ in 0..10 {
            let _ = table.page_mut(id);
        }
        assert_eq!(table.resized.len(), 1);
        table.count_lens();
        assert!(table.resized.is_empty());
        let _ = table.page_mut(id);
        assert_eq!(table.resized.len(), 1);
    }
}
