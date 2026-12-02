use crate::memory::MemorySnapshot;
use crate::{
    CountRange, Direction, Error, Exists, Get, GetMany, KeyValue, Scan, ScanKeys, Snapshot,
};
use std::collections::BTreeMap;
use std::ops::Bound;

/// A view of a [DiskStore](crate::disk::DiskStore) as it was at one moment.
///
/// # Note
/// - It holds a copy of the store's entries.
#[derive(Debug)]
pub struct DiskSnapshot {
    snapshot: MemorySnapshot,
}

impl DiskSnapshot {
    //! Construction

    /// Creates the [DiskSnapshot] with the `values`, as of the commit with the `sequence` number.
    pub(super) fn new(sequence: u64, values: BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        Self {
            snapshot: MemorySnapshot::new(sequence, values),
        }
    }
}

impl Snapshot for DiskSnapshot {
    fn sequence(&self) -> u64 {
        self.snapshot.sequence()
    }
}

impl Get for DiskSnapshot {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.snapshot.get_into(key, value).await
    }
}

impl GetMany for DiskSnapshot {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        self.snapshot.get_many_into(keys, values).await
    }
}

impl Exists for DiskSnapshot {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.snapshot.exists(key).await
    }
}

impl Scan for DiskSnapshot {
    async fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> Result<(), Error> {
        self.snapshot
            .scan_into(start, end, direction, limit, entries)
            .await
    }
}

impl ScanKeys for DiskSnapshot {
    async fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        self.snapshot
            .scan_keys_into(start, end, direction, limit, keys)
            .await
    }
}

impl CountRange for DiskSnapshot {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        self.snapshot.count_range(start, end).await
    }
}
