use crate::Error;
use std::ops::Bound;

/// Something that deletes ranges of keys.
pub trait DeleteRange {
    /// Deletes the keys between the `start` and the `end`.
    ///
    /// # Note
    /// - An empty or backwards range deletes nothing.
    /// - In a transaction, keys that others commit to the range before it commits are deleted too.
    fn delete_range(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}
