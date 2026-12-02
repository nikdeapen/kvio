use crate::disk::Tree;
use crate::{
    Bounds, Buffers, CountRange, Direction, Error, Exists, Get, GetMany, IndexEntry, IndexStore,
    KeyValue, Scan, ScanKeys, Snapshot,
};
use std::ops::Bound;
use std::sync::RwLockReadGuard;

/// A view of a [DiskStore](crate::disk::DiskStore) as it was at one moment.
///
/// # Note
/// - It reads the store's entries as of its sequence number.
/// - The store keeps the old values it can read until it's dropped.
#[derive(Debug)]
pub struct DiskSnapshot<'a> {
    store: &'a IndexStore<Tree>,
    sequence: u64,
}

impl<'a> DiskSnapshot<'a> {
    //! Construction

    /// Creates the [DiskSnapshot] of the entries of the `store` as they are now.
    pub(super) fn new(store: &'a IndexStore<Tree>) -> Self {
        let sequence: u64 = store.read().pin();
        Self { store, sequence }
    }
}

impl Drop for DiskSnapshot<'_> {
    fn drop(&mut self) {
        self.store.read().unpin(self.sequence);
    }
}

impl Snapshot for DiskSnapshot<'_> {
    fn sequence(&self) -> u64 {
        self.sequence
    }
}

impl DiskSnapshot<'_> {
    //! Reads

    /// Reads the `key` and gives what the `convert` function makes of its value.
    fn read<T>(&self, key: &[u8], convert: impl FnOnce(Option<&[u8]>) -> T) -> T {
        let tree: RwLockReadGuard<Tree> = self.store.read();
        let entry: Option<IndexEntry> = tree.get_at(key, self.sequence);
        convert(entry.map(|entry| entry.value))
    }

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
        let tree: RwLockReadGuard<Tree> = self.store.read();
        let entries = tree.range_at(start, end, direction, self.sequence);
        let mut count: usize = 0;
        for (key, entry) in entries.take(limit) {
            visit(count, key, entry.value);
            count += 1;
        }
        count
    }
}

impl Get for DiskSnapshot<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        Ok(self.read(key, |bytes| Buffers::set_bytes(value, bytes)))
    }
}

impl GetMany for DiskSnapshot<'_> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        values.truncate(keys.len());
        for (index, key) in keys.iter().enumerate() {
            self.read(key, |value| Buffers::set_value(values, index, value));
        }
        Ok(())
    }
}

impl Exists for DiskSnapshot<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        Ok(self.read(key, |value| value.is_some()))
    }
}

impl Scan for DiskSnapshot<'_> {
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

impl ScanKeys for DiskSnapshot<'_> {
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

impl CountRange for DiskSnapshot<'_> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let count: usize = self.scan_with(start, end, Direction::Forward, usize::MAX, |_, _, _| {});
        Ok(count as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::suite::block_on;
    use crate::transact::Isolation;
    use crate::{IndexTransaction, Set};

    #[test]
    fn drop_unpins_its_sequence() {
        let store: IndexStore<Tree> = IndexStore::default();
        let transaction: IndexTransaction<Tree> = store.begin(Isolation::Serializable);
        assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
        assert_eq!(transaction.commit_logged(|_, _, _| Ok(())), Ok(1));
        let snapshots: [DiskSnapshot; 2] = [DiskSnapshot::new(&store), DiskSnapshot::new(&store)];
        assert_eq!(
            snapshots.each_ref().map(|snapshot| snapshot.sequence()),
            [1, 1]
        );
        let [first, second] = snapshots;
        drop(first);
        assert!(store.read().is_pinned());
        drop(second);
        assert!(!store.read().is_pinned());
    }
}
