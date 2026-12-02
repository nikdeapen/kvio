use crate::{Direction, Error};
use std::ops::Bound;

/// Something that scans ranges of keys.
pub trait Scan: Sync {
    /// Gets the entries between the `start` and the `end` into the `entries` buffer, in the
    /// `direction`, up to the `limit`.
    ///
    /// # Note
    /// - The `start` is the low bound and the `end` is the high bound, in both directions.
    /// - An empty or backwards range gives no entries.
    /// - The buffer is replaced, and its allocations are reused.
    fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Gets the entries between the `start` and the `end`, in the `direction`, up to the `limit`.
    ///
    /// # Note
    /// - The `start` is the low bound and the `end` is the high bound, in both directions.
    /// - An empty or backwards range gives no entries.
    /// - The entries are new allocations. See [Scan::scan_into].
    fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<KeyValue>, Error>> + Send {
        async move {
            let mut entries: Vec<KeyValue> = Vec::default();
            self.scan_into(start, end, direction, limit, &mut entries)
                .await?;
            Ok(entries)
        }
    }
}

/// A key and its value.
pub type KeyValue = (Vec<u8>, Vec<u8>);
