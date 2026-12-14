use crate::{Direction, Error, prefix_end};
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

    /// Gets entries starting with `prefix` into `entries`, in `direction`, up to `limit`.
    fn scan_prefix_into(
        &self,
        prefix: &[u8],
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async move {
            let start: Bound<&[u8]> = if prefix.is_empty() {
                Bound::Unbounded
            } else {
                Bound::Included(prefix)
            };
            let end_key: Option<Vec<u8>> = prefix_end(prefix);
            let end: Bound<&[u8]> = end_key.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            self.scan_into(start, end, direction, limit, entries).await
        }
    }

    /// Gets entries starting with `prefix`, in `direction`, up to `limit`.
    fn scan_prefix(
        &self,
        prefix: &[u8],
        direction: Direction,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<KeyValue>, Error>> + Send {
        async move {
            let mut entries: Vec<KeyValue> = Vec::default();
            self.scan_prefix_into(prefix, direction, limit, &mut entries)
                .await?;
            Ok(entries)
        }
    }
}

/// A key and its value.
pub type KeyValue = (Vec<u8>, Vec<u8>);
