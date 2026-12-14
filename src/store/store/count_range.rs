use crate::{Error, prefix_end};
use std::ops::Bound;

/// Something that counts ranges of keys.
pub trait CountRange: Sync {
    /// Counts the keys between the `start` and the `end`.
    ///
    /// # Note
    /// - An empty or backwards range gives zero.
    fn count_range(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> impl Future<Output = Result<u64, Error>> + Send;

    /// Counts all keys starting with `prefix`.
    fn count_prefix(&self, prefix: &[u8]) -> impl Future<Output = Result<u64, Error>> + Send {
        async move {
            let start: Bound<&[u8]> = if prefix.is_empty() {
                Bound::Unbounded
            } else {
                Bound::Included(prefix)
            };
            let end_key: Option<Vec<u8>> = prefix_end(prefix);
            let end: Bound<&[u8]> = end_key.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            self.count_range(start, end).await
        }
    }
}
