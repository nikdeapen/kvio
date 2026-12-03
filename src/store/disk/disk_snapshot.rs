use crate::disk::{MissingPage, StoreFile, Tree};
use crate::{
    Bounds, Buffers, CountRange, Direction, Error, Exists, Get, GetMany, IndexEntry, IndexStore,
    KeyValue, ReadStop, Scan, ScanKeys, ScanPosition, Snapshot,
};
use std::ops::Bound;
use std::sync::RwLockReadGuard;

/// A view of a [DiskStore](crate::disk::DiskStore) as it was at one moment.
///
/// # Note
/// - It reads the store's entries as of its sequence number.
/// - The store keeps the old values it can read until it's dropped.
/// - It reads the pages it needs from the store's file, as the store's transactions do.
#[derive(Debug)]
pub struct DiskSnapshot<'a> {
    store: &'a IndexStore<Tree>,
    file: &'a StoreFile,
    sequence: u64,
}

impl<'a> DiskSnapshot<'a> {
    //! Construction

    /// Creates the [DiskSnapshot] of the entries of the `store` as they are now.
    ///
    /// # Note
    /// - It reads the pages it needs from the `file`.
    pub(super) fn new(store: &'a IndexStore<Tree>, file: &'a StoreFile) -> Self {
        let sequence: u64 = store.read().pin();
        Self {
            store,
            file,
            sequence,
        }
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
    async fn read<T>(
        &self,
        key: &[u8],
        mut convert: impl FnMut(Option<&[u8]>) -> T,
    ) -> Result<T, Error> {
        let attempt = || self.try_read(key, &mut convert);
        self.store.retry(self.file, attempt).await
    }

    /// Reads the `key` and gives what the `convert` function makes of its value.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the page the key is in, if it's yet to be read.
    fn try_read<T>(
        &self,
        key: &[u8],
        convert: &mut impl FnMut(Option<&[u8]>) -> T,
    ) -> Result<T, ReadStop<MissingPage>> {
        let tree: RwLockReadGuard<Tree> = self.store.read();
        let entry: Option<IndexEntry> =
            tree.get_at(key, self.sequence).map_err(ReadStop::Missing)?;
        Ok(convert(entry.map(|entry| entry.value)))
    }

    /// Scans the entries between the `start` and the `end`, in the `direction`, up to the `limit`.
    ///
    /// # Note
    /// - Each entry is given to the `visit` function, with its index.
    /// - It gives the number of entries.
    /// - A scan that stops at a page to read goes on after the last key it passed.
    async fn scan_with(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        mut visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<usize, Error> {
        if limit == 0 || Bounds::is_empty(start, end) {
            return Ok(0);
        }
        let mut position: ScanPosition = ScanPosition::default();
        let attempt = || self.scan_on(start, end, direction, limit, &mut position, &mut visit);
        self.store.retry(self.file, attempt).await?;
        Ok(position.count())
    }

    /// Scans on from the `position`, as [DiskSnapshot::scan_with] does.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the page the scan stopped at. The position moves up to it.
    fn scan_on(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        position: &mut ScanPosition,
        visit: &mut impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<(), ReadStop<MissingPage>> {
        let tree: RwLockReadGuard<Tree> = self.store.read();
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = position.rest(start, end, direction);
        let mut entries = tree.range_at(start, end, direction, self.sequence);
        let (mut count, mut last): (usize, Option<&[u8]>) = (position.count(), None);
        let missing: Option<MissingPage> = loop {
            match entries.next().filter(|_| count < limit) {
                None => break None,
                Some(Err(missing)) => break Some(missing),
                Some(Ok((key, entry))) => {
                    visit(count, key, entry.value);
                    (count, last) = (count + 1, Some(key));
                }
            }
        };
        let last: Option<Vec<u8>> = last.map(<[u8]>::to_vec);
        position.advance(count - position.count(), last.as_deref());
        missing.map_or(Ok(()), |missing| Err(ReadStop::Missing(missing)))
    }
}

impl Get for DiskSnapshot<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read(key, |bytes| Buffers::set_bytes(value, bytes))
            .await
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
            self.read(key, |value| Buffers::set_value(values, index, value))
                .await?;
        }
        Ok(())
    }
}

impl Exists for DiskSnapshot<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read(key, |value| value.is_some()).await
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
        let count: usize = self
            .scan_with(start, end, direction, limit, |index, key, value| {
                Buffers::set_entry(entries, index, key, value)
            })
            .await?;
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
        let count: usize = self
            .scan_with(start, end, direction, limit, |index, key, _| {
                Buffers::set_key(keys, index, key)
            })
            .await?;
        keys.truncate(count);
        Ok(())
    }
}

impl CountRange for DiskSnapshot<'_> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let count: usize = self
            .scan_with(start, end, Direction::Forward, usize::MAX, |_, _, _| {})
            .await?;
        Ok(count as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::FaultFile;
    use crate::store::suite::block_on;
    use crate::transact::Isolation;
    use crate::{IndexTransaction, Set};

    #[test]
    fn drop_unpins_its_sequence() {
        let store: IndexStore<Tree> = IndexStore::default();
        let file: StoreFile = StoreFile::Fault(FaultFile::new());
        let transaction: IndexTransaction<Tree> = store.begin(Isolation::Serializable, &file);
        assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(transaction.commit_logged(|_, _, _| Ok(()))), Ok(1));
        let snapshots: [DiskSnapshot; 2] = [
            DiskSnapshot::new(&store, &file),
            DiskSnapshot::new(&store, &file),
        ];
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
