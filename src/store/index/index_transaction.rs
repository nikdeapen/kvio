use crate::store::index::{Reads, Writes};
use crate::transact::{Isolation, Savepoint};
use crate::{
    Bounds, Buffers, CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany,
    Index, IndexEntry, IndexStore, KeyRange, KeyValue, KeyWrites, ReadStop, Scan, ScanKeys,
    ScanPosition, Set, SetStamped,
};
use std::iter::Peekable;
use std::mem;
use std::ops::Bound;
use std::sync::{Mutex, MutexGuard, PoisonError, RwLockReadGuard, RwLockWriteGuard};

/// A transaction on an [IndexStore].
///
/// # Note
/// - Each read checks that the earlier reads still match.
/// - A read that stops at a part of the index to load loads it, then reads on.
#[derive(Debug)]
pub(crate) struct IndexTransaction<'a, I: Index> {
    store: &'a IndexStore<I>,
    isolation: Isolation,
    file: &'a I::File,
    access: Mutex<AccessSet>,
}

/// The reads and writes of an [IndexTransaction].
#[derive(Debug, Default)]
struct AccessSet {
    /// The store's version when the reads were last checked.
    version: u64,

    reads: Reads,
    writes: Writes,

    /// Each savepoint with the writes as they were when it was made, oldest first.
    savepoints: Vec<(Savepoint, Writes)>,
}

/// What a merge of the committed entries and the written keys gave.
#[derive(Debug)]
struct Merged<M> {
    /// The number of entries.
    count: usize,

    /// The key and version of each committed entry that the merge passed, in its order.
    seen: Vec<(Vec<u8>, u64)>,

    /// The last key the merge passed, if it stopped before the end of the range.
    last: Option<Vec<u8>>,

    /// The part of the index that the merge stopped at, which is yet to be loaded.
    missing: Option<M>,
}

/// A committed entry with its key, unless the index is missing the part it's in.
type Committed<'a, M> = Result<(&'a [u8], IndexEntry<'a>), M>;

/// A written key with what was written to it.
type Written<'a> = (&'a Vec<u8>, &'a Option<Vec<u8>>);

impl<'a, I: Index> IndexTransaction<'a, I> {
    //! Construction

    /// Creates the [IndexTransaction], which loads the parts of the index it needs from the `file`.
    pub(super) fn new(store: &'a IndexStore<I>, isolation: Isolation, file: &'a I::File) -> Self {
        let access: AccessSet = AccessSet {
            version: store.sequence(),
            ..AccessSet::default()
        };
        Self {
            store,
            isolation,
            file,
            access: Mutex::new(access),
        }
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Locks

    /// Locks the reads and writes.
    fn access(&self) -> MutexGuard<'_, AccessSet> {
        self.access.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<I: Index> IndexTransaction<'_, I> {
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
    /// - [ReadStop::Missing] with the part of the index the key is in, if it's yet to be loaded.
    fn try_read<T>(
        &self,
        key: &[u8],
        convert: &mut impl FnMut(Option<&[u8]>) -> T,
    ) -> Result<T, ReadStop<I::Missing>> {
        let mut access: MutexGuard<AccessSet> = self.access();
        if let Some(value) = access.writes.get(key) {
            return Ok(convert(value.map(Vec::as_slice)));
        }
        let index: RwLockReadGuard<I> = self.store.read();
        access.reads.validate(access.version, &*index)?;
        access.version = index.version();
        let entry: Option<IndexEntry> = index.get(key).map_err(ReadStop::Missing)?;
        access.reads.add_key(key, entry.map(|entry| entry.version));
        Ok(convert(entry.map(|entry| entry.value)))
    }
}

impl<M> Merged<M> {
    //! Construction

    /// Creates the [Merged] of a merge that is yet to pass a key.
    fn new() -> Self {
        Self {
            count: 0,
            seen: Vec::default(),
            last: None,
            missing: None,
        }
    }
}

impl<M> Merged<M> {
    //! Passes

    /// Passes the `key`, with its committed `entry` and its `write`, and gives its value if any.
    ///
    /// # Note
    /// - A key that isn't written takes its value from the entry, unless the `writes` deleted it.
    fn pass<'v>(
        &mut self,
        key: &[u8],
        entry: Option<IndexEntry<'v>>,
        write: Option<&'v Option<Vec<u8>>>,
        writes: &Writes,
    ) -> Option<&'v [u8]> {
        if let Some(entry) = entry {
            self.seen.push((key.to_vec(), entry.version));
        }
        let value: Option<&[u8]> = match write {
            Some(write) => write.as_deref(),
            None if writes.is_range_deleted(key) => None,
            None => entry.map(|entry| entry.value),
        };
        self.count += usize::from(value.is_some());
        value
    }

    /// Gets the part of the range between the `start` and the `end` that the merge covered.
    ///
    /// # Note
    /// - It goes up to the last key the merge passed, in the `direction`.
    /// - It gives nothing if the merge stopped before it passed a key.
    fn covered(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
    ) -> Option<KeyRange> {
        let (start, end): KeyRange = (start.map(<[u8]>::to_vec), end.map(<[u8]>::to_vec));
        match (&self.last, direction) {
            (None, _) if self.missing.is_some() => None,
            (None, _) => Some((start, end)),
            (Some(last), Direction::Forward) => Some((start, Bound::Included(last.clone()))),
            (Some(last), Direction::Reverse) => Some((Bound::Included(last.clone()), end)),
        }
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Scans

    /// Merges the `committed` entries with the `written` keys of the `writes`, up to the `limit`.
    ///
    /// # Note
    /// - Both are in the order of the `direction`, and so are the merged entries.
    /// - Each merged entry is given to the `visit` function, with its index.
    /// - It stops at a part of the index that is yet to be loaded.
    fn merge<'k>(
        committed: impl Iterator<Item = Committed<'k, I::Missing>>,
        written: impl Iterator<Item = Written<'k>>,
        writes: &Writes,
        direction: Direction,
        limit: usize,
        mut visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> Merged<I::Missing> {
        let mut committed = committed.peekable();
        let mut written = written.peekable();
        let mut merged: Merged<I::Missing> = Merged::new();
        let mut last: Option<&[u8]> = None;
        while merged.count < limit {
            let key: &[u8] = match Self::next_key(&mut committed, written.peek(), direction) {
                Ok(Some(key)) => key,
                Ok(None) => return merged,
                Err(missing) => {
                    merged.missing = Some(missing);
                    break;
                }
            };
            let entry = committed.next_if(|found| matches!(found, Ok((found, _)) if *found == key));
            let write = written.next_if(|(written, _)| written.as_slice() == key);
            let entry: Option<IndexEntry> = entry.and_then(Result::ok).map(|(_, entry)| entry);
            let index: usize = merged.count;
            if let Some(value) = merged.pass(key, entry, write.map(|(_, write)| write), writes) {
                visit(index, key, value);
            }
            last = Some(key);
        }
        merged.last = last.map(<[u8]>::to_vec);
        merged
    }

    /// Gets the next key of a merge of the `committed` entries and the `written` key.
    ///
    /// # Note
    /// - It's the first of the two in the `direction`. It gives nothing if there are neither.
    ///
    /// # Errors
    /// - The part of the index that the committed entries stopped at, which is yet to be loaded.
    fn next_key<'k>(
        committed: &mut Peekable<impl Iterator<Item = Committed<'k, I::Missing>>>,
        written: Option<&Written<'k>>,
        direction: Direction,
    ) -> Result<Option<&'k [u8]>, I::Missing> {
        if let Some(Err(missing)) = committed.next_if(Result::is_err) {
            return Err(missing);
        }
        let committed: Option<&[u8]> = match committed.peek() {
            Some(Ok((key, _))) => Some(key),
            _ => None,
        };
        let written: Option<&[u8]> = written.map(|(key, _)| key.as_slice());
        Ok(match (committed, written, direction) {
            (Some(committed), Some(written), Direction::Forward) => Some(committed.min(written)),
            (Some(committed), Some(written), Direction::Reverse) => Some(committed.max(written)),
            (committed, written, _) => committed.or(written),
        })
    }

    /// Scans the entries between the `start` and the `end`, in the `direction`, up to the `limit`.
    ///
    /// # Note
    /// - Each entry is given to the `visit` function, with its index.
    /// - It gives the number of entries.
    /// - A scan that stops at a part of the index to load goes on after the last key it passed.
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

    /// Scans on from the `position`, as [IndexTransaction::scan_with] does.
    ///
    /// # Note
    /// - The part of the range it covered is added to the reads, and the position moves past it.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the part of the index the scan stopped at.
    fn scan_on(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        position: &mut ScanPosition,
        visit: &mut impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<(), ReadStop<I::Missing>> {
        let mut guard: MutexGuard<AccessSet> = self.access();
        let access: &mut AccessSet = &mut guard;
        let index: RwLockReadGuard<I> = self.store.read();
        access.reads.validate(access.version, &*index)?;
        access.version = index.version();
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = position.rest(start, end, direction);
        let committed = index.range(start, end, direction);
        let written = access.writes.range(start, end);
        let (writes, offset): (&Writes, usize) = (&access.writes, position.count());
        let visit = |index: usize, key: &[u8], value: &[u8]| visit(offset + index, key, value);
        let rest: usize = limit - offset;
        let mut merged: Merged<I::Missing> = match direction {
            Direction::Forward => Self::merge(committed, written, writes, direction, rest, visit),
            Direction::Reverse => {
                Self::merge(committed, written.rev(), writes, direction, rest, visit)
            }
        };
        Self::add_read(&mut access.reads, &mut merged, start, end, direction);
        position.advance(merged.count, merged.last.as_deref());
        merged
            .missing
            .map_or(Ok(()), |missing| Err(ReadStop::Missing(missing)))
    }

    /// Adds the part of the range between the `start` and the `end` that the `merged` covered.
    ///
    /// # Note
    /// - A scan that hit its limit only depends on the keys up to the last one it returned.
    fn add_read(
        reads: &mut Reads,
        merged: &mut Merged<I::Missing>,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
    ) {
        let Some((start, end)) = merged.covered(start, end, direction) else {
            return;
        };
        let mut seen: Vec<(Vec<u8>, u64)> = mem::take(&mut merged.seen);
        if direction == Direction::Reverse {
            seen.reverse();
        }
        reads.add_range(start, end, seen);
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Commit

    /// Commits the transaction, and hands its writes to the `log` before they apply.
    ///
    /// # Note
    /// - The `log` gets the commit's sequence number, its deleted ranges and its written keys.
    /// - A commit that wrote nothing isn't logged, and gets the sequence number it saw last.
    /// - The parts of the index that the commit needs are loaded first.
    ///
    /// # Errors
    /// - [Error::Conflict] if it conflicts with another transaction.
    /// - The error of the `log`, in which case the commit doesn't happen.
    /// - The error of a load, in which case the commit doesn't happen.
    pub(crate) async fn commit_logged(
        self,
        mut log: impl FnMut(u64, &[KeyRange], &KeyWrites) -> Result<(), Error>,
    ) -> Result<u64, Error> {
        let (store, file): (&IndexStore<I>, &I::File) = (self.store, self.file);
        let mut access: AccessSet = self
            .access
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if access.writes.is_empty() {
            return Ok(access.version);
        }
        let attempt = || Self::try_commit(store, &mut access, &mut log);
        store.retry(file, attempt).await
    }

    /// Commits the writes of the `access` to the `store`, and hands them to the `log` first.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with a part of the index that the commit needs, to load first.
    fn try_commit(
        store: &IndexStore<I>,
        access: &mut AccessSet,
        log: &mut impl FnMut(u64, &[KeyRange], &KeyWrites) -> Result<(), Error>,
    ) -> Result<u64, ReadStop<I::Missing>> {
        let mut index: RwLockWriteGuard<I> = store.write();
        access.reads.validate(access.version, &*index)?;
        let sequence: u64 = index.version() + 1;
        if let Some(missing) = access.writes.missing(&*index, sequence) {
            return Err(ReadStop::Missing(missing));
        }
        let writes: Writes = mem::take(&mut access.writes);
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = writes.into_parts(sequence);
        log(sequence, &ranges, &keys)?;
        index.apply(sequence, ranges, keys);
        Ok(sequence)
    }
}

impl<I: Index> Get for IndexTransaction<'_, I> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read(key, |bytes| Buffers::set_bytes(value, bytes))
            .await
    }
}

impl<I: Index> GetMany for IndexTransaction<'_, I> {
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

impl<I: Index> Exists for IndexTransaction<'_, I> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read(key, |value| value.is_some()).await
    }
}

impl<I: Index> Set for IndexTransaction<'_, I> {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.access().writes.add_set(key, value);
        Ok(())
    }
}

impl<I: Index> SetStamped for IndexTransaction<'_, I> {
    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<(), Error> {
        self.access().writes.add_set_stamped(prefix, suffix, value);
        Ok(())
    }
}

impl<I: Index> Delete for IndexTransaction<'_, I> {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.access().writes.add_delete(key);
        Ok(())
    }
}

impl<I: Index> DeleteRange for IndexTransaction<'_, I> {
    async fn delete_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<(), Error> {
        if !Bounds::is_empty(start, end) {
            self.access().writes.add_delete_range(start, end);
        }
        Ok(())
    }
}

impl<I: Index> Scan for IndexTransaction<'_, I> {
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

impl<I: Index> ScanKeys for IndexTransaction<'_, I> {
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

impl<I: Index> CountRange for IndexTransaction<'_, I> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let count: usize = self
            .scan_with(start, end, Direction::Forward, usize::MAX, |_, _, _| {})
            .await?;
        Ok(count as u64)
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Transaction

    /// Gets the isolation of the transaction.
    pub(crate) fn isolation(&self) -> Isolation {
        self.isolation
    }

    /// Gets the sequence number of the last commit that the transaction saw.
    pub(crate) fn sequence(&self) -> u64 {
        self.access().version
    }

    /// Makes a savepoint of the writes as they are now.
    pub(crate) fn savepoint(&self) -> Savepoint {
        let mut access: MutexGuard<AccessSet> = self.access();
        let savepoint: Savepoint = Savepoint::new(self.store.next_savepoint_id());
        let writes: Writes = access.writes.clone();
        access.savepoints.push((savepoint, writes));
        savepoint
    }

    /// Discards the writes made after the `savepoint`.
    ///
    /// # Note
    /// - The savepoints made after it are gone. It stays, and can be rolled back to again.
    ///
    /// # Errors
    /// - [Error::UnknownSavepoint] if the savepoint isn't in the transaction.
    pub(crate) fn rollback_to(&self, savepoint: Savepoint) -> Result<(), Error> {
        let mut access: MutexGuard<AccessSet> = self.access();
        let index: usize = access
            .savepoints
            .iter()
            .position(|(saved, _)| *saved == savepoint)
            .ok_or(Error::UnknownSavepoint)?;
        access.savepoints.truncate(index + 1);
        access.writes = access.savepoints[index].1.clone();
        Ok(())
    }
}
