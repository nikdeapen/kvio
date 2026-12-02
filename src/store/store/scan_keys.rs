use crate::{Direction, Error};
use std::ops::Bound;

/// Something that scans ranges of keys without their values.
pub trait ScanKeys: Sync {
    /// Gets the keys between the `start` and the `end` into the `keys` buffer, in the
    /// `direction`, up to the `limit`.
    ///
    /// # Note
    /// - The `start` is the low bound and the `end` is the high bound, in both directions.
    /// - An empty or backwards range gives no keys.
    /// - The buffer is replaced, and its allocations are reused.
    fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Gets the keys between the `start` and the `end`, in the `direction`, up to the `limit`.
    ///
    /// # Note
    /// - The `start` is the low bound and the `end` is the high bound, in both directions.
    /// - An empty or backwards range gives no keys.
    /// - The keys are new allocations. See [ScanKeys::scan_keys_into].
    fn scan_keys(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<Vec<u8>>, Error>> + Send {
        async move {
            let mut keys: Vec<Vec<u8>> = Vec::default();
            self.scan_keys_into(start, end, direction, limit, &mut keys)
                .await?;
            Ok(keys)
        }
    }
}
