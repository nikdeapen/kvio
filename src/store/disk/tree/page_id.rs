/// The id of a page of a [Tree](crate::disk::Tree), as its place in the tree's
/// [PageTable](crate::disk::PageTable).
#[must_use]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct PageId {
    index: usize,
}

impl PageId {
    //! Construction

    /// Creates the [PageId].
    pub(crate) fn new(index: usize) -> Self {
        Self { index }
    }
}

impl PageId {
    //! Properties

    /// Gets the page's place in the table.
    pub(crate) fn index(self) -> usize {
        self.index
    }
}
