use crate::{
    Bounds, Buffers, CountRange, Direction, Error, Exists, Get, GetMany, KeyValue, Scan, ScanKeys,
    Snapshot,
};
use std::collections::BTreeMap;
use std::ops::Bound;

/// A view of a [MemoryStore](crate::memory::MemoryStore) as it was at one moment.
///
/// # Note
/// - It holds a copy of the store's entries.
#[derive(Debug)]
pub struct MemorySnapshot {
    sequence: u64,
    values: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl MemorySnapshot {
    //! Construction

    /// Creates the [MemorySnapshot].
    pub(super) fn new(sequence: u64, values: BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        Self { sequence, values }
    }
}

impl MemorySnapshot {
    //! Conversion

    /// Converts the snapshot into its sequence number and its copy of the entries.
    pub(crate) fn into_parts(self) -> (u64, BTreeMap<Vec<u8>, Vec<u8>>) {
        (self.sequence, self.values)
    }
}

impl Snapshot for MemorySnapshot {
    fn sequence(&self) -> u64 {
        self.sequence
    }
}

impl MemorySnapshot {
    //! Scans

    /// Scans the entries between the `start` and the `end`, in the `direction`, up to the `limit`.
    ///
    /// # Note
    /// - Each entry is given to the `visit` function, with its index.
    /// - It gives the number of entries.
    fn scan_with(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        mut visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> usize {
        if limit == 0 || Bounds::is_empty(start, end) {
            return 0;
        }
        let values = self.values.range::<[u8], _>((start, end));
        let mut count: usize = 0;
        let mut visit_next = |(key, value): (&Vec<u8>, &Vec<u8>)| {
            visit(count, key, value);
            count += 1;
        };
        match direction {
            Direction::Forward => values.take(limit).for_each(&mut visit_next),
            Direction::Reverse => values.rev().take(limit).for_each(&mut visit_next),
        }
        count
    }
}

impl Get for MemorySnapshot {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        let bytes: Option<&[u8]> = self.values.get(key).map(Vec::as_slice);
        Ok(Buffers::set_bytes(value, bytes))
    }
}

impl GetMany for MemorySnapshot {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        values.truncate(keys.len());
        for (index, key) in keys.iter().enumerate() {
            let value: Option<&[u8]> = self.values.get(*key).map(Vec::as_slice);
            Buffers::set_value(values, index, value);
        }
        Ok(())
    }
}

impl Exists for MemorySnapshot {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        Ok(self.values.contains_key(key))
    }
}

impl Scan for MemorySnapshot {
    async fn scan_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        entries: &mut Vec<KeyValue>,
    ) -> Result<(), Error> {
        let count: usize = self.scan_with(start, end, direction, limit, |index, key, value| {
            Buffers::set_entry(entries, index, key, value)
        });
        entries.truncate(count);
        Ok(())
    }
}

impl ScanKeys for MemorySnapshot {
    async fn scan_keys_into(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        keys: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        let count: usize = self.scan_with(start, end, direction, limit, |index, key, _| {
            Buffers::set_key(keys, index, key)
        });
        keys.truncate(count);
        Ok(())
    }
}

impl CountRange for MemorySnapshot {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        if Bounds::is_empty(start, end) {
            return Ok(0);
        }
        Ok(self.values.range::<[u8], _>((start, end)).count() as u64)
    }
}
