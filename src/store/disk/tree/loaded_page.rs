use crate::disk::{BlockId, MissingPage, Page};

/// A page of a [Tree](crate::disk::Tree) that was read from the file, to add to the tree.
#[derive(Debug)]
pub(crate) struct LoadedPage {
    /// The page as it was missing from the tree.
    pub(crate) missing: MissingPage,

    /// The page, with no children yet.
    pub(crate) page: Page,

    /// The first block of each of the page's children.
    pub(crate) children: Vec<BlockId>,

    /// The blocks of the page.
    pub(crate) blocks: Vec<BlockId>,
}
