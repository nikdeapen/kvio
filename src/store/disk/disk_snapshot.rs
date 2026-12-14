use crate::disk::{MissingPage, StoreFile, Tree, ValueRun};
use crate::{
    Bounds, Buffers, CountRange, Direction, Error, Exists, Get, GetMany, Index, IndexEntry,
    IndexRead, IndexStore, IndexValue, KeyValue, ReadStop, Scan, ScanKeys, ScanPosition, Snapshot,
    ValueRead,
};
use std::ops::Bound;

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
        if let Some(index) = self.store.try_read() {
            index.unpin(self.sequence);
        }
    }
}

impl Snapshot for DiskSnapshot<'_> {
    fn sequence(&self) -> u64 {
        self.sequence
    }
}

impl DiskSnapshot<'_> {
    //! Reads

    /// Reads the value of the `key` into the `buffer`, and gives whether the key has one.
    ///
    /// # Note
    /// - Without a buffer, it only checks whether the key has a value.
    /// - A value in the file is read once the tree is unlocked. The snapshot's pin keeps it there.
    async fn read(&self, key: &[u8], mut buffer: Option<&mut Vec<u8>>) -> Result<bool, Error> {
        let attempt = || self.try_read(key, buffer.as_deref_mut());
        match (self.store.retry(self.file, attempt).await?, buffer) {
            (ValueRead::Stored(run), Some(buffer)) => {
                Tree::read_value(self.file, run, buffer).await?;
                Ok(true)
            }
            (ValueRead::Stored(_), None) => Ok(true),
            (ValueRead::Done(exists), _) => Ok(exists),
        }
    }

    /// Reads the value of the `key` into the `buffer`, unless it's in the file.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the page the key is in, if it's yet to be read.
    fn try_read(
        &self,
        key: &[u8],
        buffer: Option<&mut Vec<u8>>,
    ) -> Result<ValueRead<ValueRun>, ReadStop<MissingPage>> {
        let tree: IndexRead<Tree> = self.store.read();
        let entry: Option<IndexEntry<ValueRun>> =
            tree.get_at(key, self.sequence).map_err(ReadStop::Missing)?;
        Ok(ValueRead::new(
            entry.map(|entry| entry.value),
            buffer,
            |run| run,
        ))
    }

    /// Scans the entries between the `start` and the `end`, in the `direction`, up to the `limit`.
    ///
    /// # Note
    /// - Each entry is given to the `visit` function, with its index.
    /// - A value in the file is given as empty. The scan gives it with its index, to read it.
    /// - It gives the number of entries.
    /// - A scan that stops at a page to read goes on after the last key it passed.
    async fn scan_with(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        mut visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<(usize, Vec<(usize, ValueRun)>), Error> {
        let mut stored: Vec<(usize, ValueRun)> = Vec::default();
        if limit == 0 || Bounds::is_empty(start, end) {
            return Ok((0, stored));
        }
        let mut position: ScanPosition = ScanPosition::default();
        let mut visit = |index: usize, key: &[u8], value: IndexValue<ValueRun>| match value {
            IndexValue::Bytes(bytes) => visit(index, key, bytes),
            IndexValue::Stored(run) => {
                visit(index, key, &[]);
                stored.push((index, run));
            }
        };
        let attempt = || self.scan_on(start, end, direction, limit, &mut position, &mut visit);
        self.store.retry(self.file, attempt).await?;
        Ok((position.count(), stored))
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
        visit: &mut impl FnMut(usize, &[u8], IndexValue<ValueRun>),
    ) -> Result<(), ReadStop<MissingPage>> {
        let tree: IndexRead<Tree> = self.store.read();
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
        drop(entries);
        position.advance(count - position.count(), last.as_deref());
        missing.map_or(Ok(()), |missing| Err(ReadStop::Missing(missing)))
    }
}

impl Get for DiskSnapshot<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read(key, Some(value)).await
    }
}

impl GetMany for DiskSnapshot<'_> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        let mut staged: Vec<Option<Vec<u8>>> = Vec::with_capacity(keys.len());
        for key in keys {
            let mut buffer: Vec<u8> = Vec::default();
            let exists: bool = self.read(key, Some(&mut buffer)).await?;
            staged.push(exists.then_some(buffer));
        }
        if values.capacity() == 0 {
            *values = staged;
        } else {
            values.resize(staged.len(), None);
            for (slot, found) in values.iter_mut().zip(staged) {
                match (slot, found) {
                    (Some(existing), Some(bytes)) if existing.capacity() >= bytes.len() => {
                        existing.clear();
                        existing.extend_from_slice(&bytes);
                    }
                    (slot, found) => *slot = found,
                }
            }
        }
        Ok(())
    }
}

impl Exists for DiskSnapshot<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read(key, None).await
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
        let mut staged: Vec<KeyValue> = Vec::default();
        let (count, stored): (usize, Vec<(usize, ValueRun)>) = self
            .scan_with(start, end, direction, limit, |index, key, value| {
                Buffers::set_entry(&mut staged, index, key, value)
            })
            .await?;
        staged.truncate(count);
        for (index, run) in stored {
            Tree::read_value(self.file, run, &mut staged[index].1).await?;
        }
        if entries.capacity() == 0 {
            *entries = staged;
        } else {
            for (index, (key, value)) in staged.into_iter().enumerate() {
                Buffers::set_entry(entries, index, &key, &value);
            }
            entries.truncate(count);
        }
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
        let mut staged: Vec<Vec<u8>> = Vec::default();
        let (count, _): (usize, Vec<(usize, ValueRun)>) = self
            .scan_with(start, end, direction, limit, |index, key, _| {
                Buffers::set_key(&mut staged, index, key)
            })
            .await?;
        staged.truncate(count);
        if keys.capacity() == 0 {
            *keys = staged;
        } else {
            for (index, key) in staged.into_iter().enumerate() {
                Buffers::set_key(keys, index, &key);
            }
            keys.truncate(count);
        }
        Ok(())
    }
}

impl CountRange for DiskSnapshot<'_> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let (count, _): (usize, Vec<(usize, ValueRun)>) = self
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
        assert_eq!(
            block_on(transaction.commit_logged(|_, _| (), |_, ()| Ok(()))),
            Ok(1)
        );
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
