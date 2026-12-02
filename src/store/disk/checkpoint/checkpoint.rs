use crate::disk::{BlockId, StoreHeader};

/// An image of a store's entries, and the durable header that names it and the log after it.
#[derive(Debug)]
pub(crate) struct Checkpoint {
    /// The header that names the image and the log.
    pub(crate) header: StoreHeader,

    /// The blocks of the image.
    pub(crate) image: Vec<BlockId>,
}
