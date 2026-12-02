use crate::disk::{Page, PageId};
use std::mem;

/// The pages of a [Tree](crate::disk::Tree), by id.
///
/// # Note
/// - The id of a removed page goes to a page added later.
#[derive(Debug, Default)]
pub(crate) struct PageTable {
    pages: Vec<Page>,

    /// The ids of the removed pages.
    free: Vec<PageId>,
}

impl PageTable {
    //! Properties

    /// Gets the page with the `id`.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page(&self, id: PageId) -> &Page {
        &self.pages[id.index()]
    }

    /// Gets the page with the `id` to change it.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn page_mut(&mut self, id: PageId) -> &mut Page {
        &mut self.pages[id.index()]
    }

    /// Gets the number of pages.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.pages.len() - self.free.len()
    }
}

impl PageTable {
    //! Change

    /// Adds the `page`, and gives its id.
    pub(crate) fn add(&mut self, page: Page) -> PageId {
        match self.free.pop() {
            Some(id) => {
                self.pages[id.index()] = page;
                id
            }
            None => {
                self.pages.push(page);
                PageId::new(self.pages.len() - 1)
            }
        }
    }

    /// Removes the page with the `id`, and gives it.
    ///
    /// # Panics
    /// - If the table never had a page with the `id`.
    pub(crate) fn remove(&mut self, id: PageId) -> Page {
        self.free.push(id);
        mem::take(&mut self.pages[id.index()])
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
}
