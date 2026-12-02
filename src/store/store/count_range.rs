use crate::Error;
use std::ops::Bound;

/// Something that counts ranges of keys.
pub trait CountRange {
    /// Counts the keys between the `start` and the `end`.
    ///
    /// # Note
    /// - An empty or backwards range gives zero.
    fn count_range(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> impl Future<Output = Result<u64, Error>> + Send;
}
