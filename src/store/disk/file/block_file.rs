use crate::Error;
use crate::disk::{BlockBuf, BlockId};

/// A file of blocks.
///
/// # Contract
/// - A write or truncate isn't durable until a sync that starts after it finishes.
/// - A crash during a write can leave each of its blocks old, new, or a mix of both.
/// - A write can still happen after its future is dropped, until a sync that starts later ends.
/// - A sync waits for every write submitted before it, including dropped ones, before returning.
/// - A block that was never written reads as unspecified bytes, or as an error past the end.
///
/// # Note
/// - Reads and writes take the buffer by value and give it back, so a dropped future can't free it.
pub(crate) trait BlockFile: Send + Sync {
    /// Gets the number of whole blocks in the file.
    fn blocks(&self) -> impl Future<Output = Result<u64, Error>> + Send;

    /// Reads the blocks from the `first` on into the `buffer`.
    fn read(
        &self,
        first: BlockId,
        buffer: BlockBuf,
    ) -> impl Future<Output = Result<BlockBuf, Error>> + Send;

    /// Writes the `buffer` to the blocks from the `first` on.
    fn write(
        &self,
        first: BlockId,
        buffer: BlockBuf,
    ) -> impl Future<Output = Result<BlockBuf, Error>> + Send;

    /// Cuts the file off before the `end` block.
    fn truncate(&self, end: BlockId) -> impl Future<Output = Result<(), Error>> + Send;

    /// Makes the writes and truncates that finished before it durable.
    fn sync(&self) -> impl Future<Output = Result<(), Error>> + Send;
}
