use crate::Error;
use crate::disk::{BlockBuf, BlockId};

/// A file of blocks.
///
/// # Contract
/// - A write isn't durable until a sync that starts after it finishes.
/// - A crash during a write can leave each of its blocks old, new, or a mix of both.
///
/// # Note
/// - Writes take the buffer by value and give it back. So a dropped future can't free it early.
pub(crate) trait BlockFile: Send + Sync {
    /// Writes the `buffer` to the blocks from the `first` on.
    fn write(
        &self,
        first: BlockId,
        buffer: BlockBuf,
    ) -> impl Future<Output = Result<BlockBuf, Error>> + Send;

    /// Makes the writes that finished before it durable.
    fn sync(&self) -> impl Future<Output = Result<(), Error>> + Send;
}
