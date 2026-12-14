use crate::{Error, prefix_end};
use std::ops::Bound;

/// Something that deletes ranges of keys.
pub trait DeleteRange: Sync {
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

    /// Deletes all keys starting with `prefix`.
    fn delete_prefix(&self, prefix: &[u8]) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
            let start: Bound<&[u8]> = if prefix.is_empty() {
                Bound::Unbounded
            } else {
                Bound::Included(prefix)
            };
            let end_key: Option<Vec<u8>> = prefix_end(prefix);
            let end: Bound<&[u8]> = end_key.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            self.delete_range(start, end).await
        }
    }
}
