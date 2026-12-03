use crate::disk::{BlockId, PageId};

/// A page of a [TreeImage](crate::disk::TreeImage), encoded for its new blocks.
#[derive(Debug)]
pub(crate) struct PageImage {
    /// The id of the page.
    pub(crate) id: PageId,

    /// The new blocks of the page.
    pub(crate) blocks: Vec<BlockId>,

    /// The encoded page.
    pub(crate) bytes: Vec<u8>,
}
