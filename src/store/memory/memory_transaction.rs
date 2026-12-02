use crate::memory::{Entry, KeyRange, KeyWrites, MemoryStore, Reads, State, Writes};
use crate::transact::{Durability, Isolation, Savepoint, Transaction};
use crate::{
    Bounds, Buffers, CountRange, Delete, DeleteRange, Direction, Error, Exists, Get, GetMany,
    KeyValue, Scan, ScanKeys, Set, SetStamped,
};
use std::iter::Peekable;
use std::ops::Bound;
use std::sync::{Mutex, MutexGuard, PoisonError, RwLockReadGuard, RwLockWriteGuard};

/// A transaction on a [MemoryStore].
///
/// # Note
/// - Each read checks that the earlier reads still match.
#[derive(Debug)]
pub struct MemoryTransaction<'a> {
    store: &'a MemoryStore,
    isolation: Isolation,
    access: Mutex<AccessSet>,
}

/// The reads and writes of a [MemoryTransaction].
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
#[derive(Debug, Default)]
struct Merged {
    /// The number of entries.
    count: usize,

    /// The key and version of each committed entry that the merge passed, in its order.
    seen: Vec<(Vec<u8>, u64)>,

    /// The key of the last entry, if the merge stopped at the limit.
    last: Option<Vec<u8>>,
}

impl<'a> MemoryTransaction<'a> {
    //! Construction

    /// Creates the [MemoryTransaction].
    pub(super) fn new(store: &'a MemoryStore, isolation: Isolation) -> Self {
        let access: AccessSet = AccessSet {
            version: store.read().version(),
            ..AccessSet::default()
        };
        Self {
            store,
            isolation,
            access: Mutex::new(access),
        }
    }
}

impl MemoryTransaction<'_> {
    //! Locks

    /// Locks the reads and writes.
    fn access(&self) -> MutexGuard<'_, AccessSet> {
        self.access.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MemoryTransaction<'_> {
    //! Reads

    /// Reads the `key` and gives what the `convert` function makes of its value.
    fn read<T>(&self, key: &[u8], convert: impl FnOnce(Option<&[u8]>) -> T) -> Result<T, Error> {
        let mut access: MutexGuard<AccessSet> = self.access();
        if let Some(value) = access.writes.get(key) {
            return Ok(convert(value.map(Vec::as_slice)));
        }
        let state: RwLockReadGuard<State> = self.store.read();
        state.validate(access.version, &access.reads)?;
        access.version = state.version();
        let entry: Option<&Entry> = state.get(key);
        access.reads.add_key(key, entry.map(|entry| entry.version));
        Ok(convert(entry.map(|entry| entry.value.as_slice())))
    }
}

impl MemoryTransaction<'_> {
    //! Scans

    /// Merges the `committed` entries with the `written` keys of the `writes`, up to the `limit`.
    ///
    /// # Note
    /// - Both are in the order of the `direction`, and so are the merged entries.
    /// - Each merged entry is given to the `visit` function, with its index.
    fn merge<'c, 'w, C, W>(
        &self,
        committed: C,
        written: W,
        writes: &Writes,
        direction: Direction,
        limit: usize,
        mut visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> Merged
    where
        C: Iterator<Item = (&'c Vec<u8>, &'c Entry)>,
        W: Iterator<Item = (&'w Vec<u8>, &'w Option<Vec<u8>>)>,
    {
        let mut committed: Peekable<C> = committed.peekable();
        let mut written: Peekable<W> = written.peekable();
        let mut merged: Merged = Merged::default();
        while merged.count < limit {
            let key: &[u8] = match (committed.peek(), written.peek()) {
                (None, None) => break,
                (Some(&(key, _)), None) | (None, Some(&(key, _))) => key,
                (Some(&(committed_key, _)), Some(&(written_key, _))) => match direction {
                    Direction::Forward => committed_key.min(written_key),
                    Direction::Reverse => committed_key.max(written_key),
                },
            };
            let entry: Option<&Entry> = committed
                .next_if(|&(committed_key, _)| committed_key.as_slice() == key)
                .map(|(_, entry)| entry);
            let write: Option<&Option<Vec<u8>>> = written
                .next_if(|&(written_key, _)| written_key.as_slice() == key)
                .map(|(_, write)| write);
            if let Some(entry) = entry {
                merged.seen.push((key.to_vec(), entry.version));
            }
            let value: Option<&Vec<u8>> = match write {
                Some(write) => write.as_ref(),
                None if writes.is_range_deleted(key) => None,
                None => entry.map(|entry| &entry.value),
            };
            if let Some(value) = value {
                visit(merged.count, key, value);
                merged.count += 1;
                if merged.count == limit {
                    merged.last = Some(key.to_vec());
                }
            }
        }
        merged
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
        visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<usize, Error> {
        if limit == 0 || Bounds::is_empty(start, end) {
            return Ok(0);
        }
        let mut guard: MutexGuard<AccessSet> = self.access();
        let access: &mut AccessSet = &mut guard;
        let state: RwLockReadGuard<State> = self.store.read();
        state.validate(access.version, &access.reads)?;
        access.version = state.version();

        // Walk the committed entries and the writes together, in the direction.
        let committed = state.range(start, end);
        let written = access.writes.range(start, end);
        let writes: &Writes = &access.writes;
        let mut merged: Merged = match direction {
            Direction::Forward => self.merge(committed, written, writes, direction, limit, visit),
            Direction::Reverse => {
                let committed = committed.rev();
                self.merge(committed, written.rev(), writes, direction, limit, visit)
            }
        };

        // A scan that hit its limit only depends on the keys up to the last one it returned.
        let mut covered_start: Bound<Vec<u8>> = start.map(<[u8]>::to_vec);
        let mut covered_end: Bound<Vec<u8>> = end.map(<[u8]>::to_vec);
        if let Some(last) = merged.last {
            match direction {
                Direction::Forward => covered_end = Bound::Included(last),
                Direction::Reverse => covered_start = Bound::Included(last),
            }
        }
        if direction == Direction::Reverse {
            merged.seen.reverse();
        }
        access
            .reads
            .add_range(covered_start, covered_end, merged.seen);
        Ok(merged.count)
    }
}

impl MemoryTransaction<'_> {
    //! Commit

    /// Commits the transaction, and hands its writes to the `log` before they apply.
    ///
    /// # Note
    /// - A commit that wrote nothing isn't logged, and gets the sequence number it saw last.
    ///
    /// # Errors
    /// - [Error::Conflict] if it conflicts with another transaction.
    /// - The error of the `log`, in which case the commit doesn't happen.
    pub(crate) fn commit_logged(
        self,
        log: impl FnOnce(u64, &[KeyRange], &KeyWrites) -> Result<(), Error>,
    ) -> Result<u64, Error> {
        let access: AccessSet = self
            .access
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if access.writes.is_empty() {
            return Ok(access.version);
        }
        let mut state: RwLockWriteGuard<State> = self.store.write();
        state.validate(access.version, &access.reads)?;
        state.apply(access.writes, log)?;
        Ok(state.version())
    }
}

impl Get for MemoryTransaction<'_> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read(key, |bytes| Buffers::set_bytes(value, bytes))
    }
}

impl GetMany for MemoryTransaction<'_> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        values.truncate(keys.len());
        for (index, key) in keys.iter().enumerate() {
            self.read(key, |value| Buffers::set_value(values, index, value))?;
        }
        Ok(())
    }
}

impl Exists for MemoryTransaction<'_> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read(key, |value| value.is_some())
    }
}

impl Set for MemoryTransaction<'_> {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.access().writes.add_set(key, value);
        Ok(())
    }
}

impl SetStamped for MemoryTransaction<'_> {
    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<(), Error> {
        self.access().writes.add_set_stamped(prefix, suffix, value);
        Ok(())
    }
}

impl Delete for MemoryTransaction<'_> {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        self.access().writes.add_delete(key);
        Ok(())
    }
}

impl DeleteRange for MemoryTransaction<'_> {
    async fn delete_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<(), Error> {
        if !Bounds::is_empty(start, end) {
            self.access().writes.add_delete_range(start, end);
        }
        Ok(())
    }
}

impl Scan for MemoryTransaction<'_> {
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
        })?;
        entries.truncate(count);
        Ok(())
    }
}

impl ScanKeys for MemoryTransaction<'_> {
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
        })?;
        keys.truncate(count);
        Ok(())
    }
}

impl CountRange for MemoryTransaction<'_> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let count: usize =
            self.scan_with(start, end, Direction::Forward, usize::MAX, |_, _, _| {})?;
        Ok(count as u64)
    }
}

impl Transaction for MemoryTransaction<'_> {
    fn isolation(&self) -> Isolation {
        self.isolation
    }

    fn sequence(&self) -> u64 {
        self.access().version
    }

    async fn savepoint(&self) -> Result<Savepoint, Error> {
        let mut access: MutexGuard<AccessSet> = self.access();
        let savepoint: Savepoint = Savepoint::new(self.store.next_savepoint_id());
        let writes: Writes = access.writes.clone();
        access.savepoints.push((savepoint, writes));
        Ok(savepoint)
    }

    async fn rollback_to(&self, savepoint: Savepoint) -> Result<(), Error> {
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

    async fn commit_with_durability(self, _durability: Durability) -> Result<u64, Error> {
        self.commit_logged(|_, _, _| Ok(()))
    }
}
