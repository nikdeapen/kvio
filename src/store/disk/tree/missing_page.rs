use crate::disk::{BlockId, PageId};

/// A page of a [Tree](crate::disk::Tree) that is yet to be read from the file.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct MissingPage {
    /// The page's id in the tree.
    pub(crate) id: PageId,

    /// The first block of the page's copy in the file.
    pub(crate) block: BlockId,

    /// The time the page was added to the tree, or last dropped from memory.
    ///
    /// # Note
    /// - It tells the page from a later page with its id, or a later drop of it.
    pub(crate) added: u64,

    /// The page's level. A leaf's level is zero.
    pub(crate) level: u8,

    /// The time that the read which stopped at the page marked its uses of the other pages with.
    pub(crate) used: u64,
}
