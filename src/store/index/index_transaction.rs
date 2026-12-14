use crate::store::index::{LaterWrites, Reads, RecentWrites, Writes};
use crate::transact::{Isolation, Savepoint};
use crate::{
    Bounds, Buffers, Committed, CountRange, Delete, DeleteRange, Direction, Error, Exists, Get,
    GetMany, Index, IndexEntry, IndexRead, IndexStore, IndexValue, IndexWrite, KeyRange, KeyValue,
    KeyWrites, PinnedVersion, ReadStop, Scan, ScanKeys, ScanPosition, Set, SetStamped, ValueRead,
};
use std::convert::Infallible;
use std::iter::Peekable;
use std::mem;
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard};

/// A transaction on an [IndexStore].
///
/// # Note
/// - Each read checks that the earlier reads still match. See [IndexTransaction::validate].
/// - A read that stops at a part of the index to load loads it, then reads on.
/// - A scan or a read of many keys that stops reads on as of the version it stopped at.
/// - A value in the index's file is read once the index is unlocked, under a pin.
#[derive(Debug)]
pub(crate) struct IndexTransaction<'a, I: Index> {
    store: &'a IndexStore<I>,
    isolation: Isolation,
    file: &'a I::File,
    snapshot: Option<PinnedVersion<'a, I>>,
    access: Mutex<AccessSet>,
}

/// The reads and writes of an [IndexTransaction].
#[derive(Debug, Default)]
struct AccessSet {
    /// The store's version when the reads were last checked.
    version: u64,

    /// The writes of the commits after the version, from the first read on.
    later: Option<Arc<LaterWrites>>,

    /// Whether a validation already conflicted, so later reads fail without holding `later`.
    conflicted: bool,

    reads: Reads,
    writes: Writes,

    /// Incremented on each mutation to `writes`, so in-flight reads restart instead of tearing.
    writes_version: u64,

    /// Each savepoint with the undo mark in `writes` when it was made, oldest first.
    savepoints: Vec<(Savepoint, usize)>,
}

/// How a commit's record is encoded and appended to a log, with the record once it's encoded.
struct CommitLog<R, E, A> {
    encode: E,
    append: A,
    record: Option<R>,
}

/// A value to read from the index's file, with an optional per-read pin that keeps it there.
type PinnedValue<'a, I> = (<I as Index>::Stored, Option<PinnedVersion<'a, I>>);

/// A scan or a read of many keys of an [IndexTransaction], as far as it got.
#[derive(Debug)]
struct ReadState<'a, I: Index> {
    /// The entries that a scan gave, or the keys that a read of many keys read.
    position: ScanPosition,

    /// The index of each value in the file with where it is, unless the read gives no values.
    stored: Option<Vec<(usize, I::Stored)>>,

    /// The pins of the versions that the read was made at, oldest first.
    ///
    /// # Note
    /// - They keep what it reads on as of the last one, and the stored values in the file.
    pins: Vec<PinnedVersion<'a, I>>,

    /// The transaction's `writes_version` when the read started, if it has started.
    writes_version: Option<u64>,
}

/// What a merge of the committed entries and the written keys gave.
#[derive(Debug)]
struct Merged<M> {
    /// The number of entries.
    count: usize,

    /// The last key the merge passed, if it stopped before the end of the range.
    last: Option<Vec<u8>>,

    /// The part of the index that the merge stopped at, which is yet to be loaded.
    missing: Option<M>,
}

/// A written key with what was written to it.
type Written<'a> = (&'a Vec<u8>, &'a Option<Vec<u8>>);

/// The bounds of a range of keys.
type KeyBounds<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

impl<'a, I: Index> IndexTransaction<'a, I> {
    //! Construction

    /// Creates the [IndexTransaction], which loads the parts of the index it needs from the `file`.
    pub(super) fn new(store: &'a IndexStore<I>, isolation: Isolation, file: &'a I::File) -> Self {
        let (version, snapshot, later): (
            u64,
            Option<PinnedVersion<'a, I>>,
            Option<Arc<LaterWrites>>,
        ) = match isolation {
            Isolation::Serializable => (store.sequence(), None, None),
            Isolation::Snapshot => {
                let index: IndexRead<I> = store.read();
                let pin: PinnedVersion<'a, I> = PinnedVersion::new(store, &index);
                let version: u64 = pin.version();
                let later: Arc<LaterWrites> = index.recent().later();
                (version, Some(pin), Some(later))
            }
        };
        let access: AccessSet = AccessSet {
            version,
            later,
            ..AccessSet::default()
        };
        Self {
            store,
            isolation,
            file,
            snapshot,
            access: Mutex::new(access),
        }
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Locks

    /// Locks the reads and writes.
    fn access(&self) -> MutexGuard<'_, AccessSet> {
        self.access.lock().expect("transaction lock poisoned")
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Validation

    /// Checks that the reads of the `access` still match, and moves them to the current version.
    ///
    /// # Note
    /// - The `index` is the one of the `store`, under a lock. Its version is the current one.
    /// - The reads match if no commit since they were last checked wrote a key that was read.
    /// - So a key that was written still conflicts if it holds what it held before.
    /// - The writes of the later commits are held from here on, for the next check.
    ///
    /// # Errors
    /// - [Error::Conflict] if the reads don't match.
    fn validate(access: &mut AccessSet, index: &I, recent: &RecentWrites) -> Result<(), Error> {
        if access.conflicted {
            return Err(Error::Conflict);
        }
        let current: u64 = index.version();
        match &access.later {
            Some(_) if access.version == current => {}
            Some(later) => match later.check(&access.reads) {
                Some(later) => access.later = Some(later),
                None => {
                    access.later = None;
                    access.conflicted = true;
                    return Err(Error::Conflict);
                }
            },
            None => access.later = Some(recent.later()),
        }
        access.version = current;
        Ok(())
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Reads

    /// Reads the value of the `key` into the `buffer`, and gives whether the key has one.
    ///
    /// # Note
    /// - Without a buffer, it only checks whether the key has a value.
    async fn read(&self, key: &[u8], mut buffer: Option<&mut Vec<u8>>) -> Result<bool, Error> {
        let attempt = || self.try_read(key, buffer.as_deref_mut());
        let read: ValueRead<PinnedValue<I>> = self.store.retry(self.file, attempt).await?;
        match (read, buffer) {
            (ValueRead::Stored((stored, pinned)), Some(buffer)) => {
                I::read_value(self.file, stored, buffer).await?;
                drop(pinned);
                Ok(true)
            }
            (ValueRead::Stored(_), None) => Ok(true),
            (ValueRead::Done(exists), _) => Ok(exists),
        }
    }

    /// Reads the value of the `key` into the `buffer`, unless it's in the index's file.
    ///
    /// # Note
    /// - A value in the file is given with a pin of the version that it was read at.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the part of the index the key is in, if it's yet to be loaded.
    fn try_read(
        &self,
        key: &[u8],
        buffer: Option<&mut Vec<u8>>,
    ) -> Result<ValueRead<PinnedValue<'_, I>>, ReadStop<I::Missing>> {
        let mut access: MutexGuard<AccessSet> = self.access();
        if access.conflicted {
            return Err(ReadStop::Failed(Error::Conflict));
        }
        if let Some(value) = access.writes.get(key) {
            let value: Option<IndexValue<Infallible>> =
                value.map(|value| IndexValue::Bytes(value.as_slice()));
            return Ok(ValueRead::new(value, buffer, |never| match never {}));
        }
        let index: IndexRead<I> = self.store.read();
        let had_later: bool = access.later.is_some();
        if self.isolation == Isolation::Serializable {
            Self::validate(&mut access, &*index, index.recent())?;
        }
        let entry: Option<IndexEntry<I::Stored>> = match index.get_at(key, access.version) {
            Ok(entry) => entry,
            Err(missing) => {
                if self.isolation == Isolation::Serializable && !had_later {
                    access.later = None;
                }
                return Err(ReadStop::Missing(missing));
            }
        };
        if self.isolation == Isolation::Serializable {
            access.reads.add_key(key);
        }
        let value: Option<IndexValue<I::Stored>> = entry.map(|entry| entry.value);
        let pin = |stored: I::Stored| {
            let pinned: Option<PinnedVersion<'_, I>> = match self.isolation {
                Isolation::Serializable => Some(PinnedVersion::new(self.store, &index)),
                Isolation::Snapshot => None,
            };
            (stored, pinned)
        };
        Ok(ValueRead::new(value, buffer, pin))
    }
}

impl<'a, I: Index> ReadState<'a, I> {
    //! Construction

    /// Creates the [ReadState] of a read that is yet to start.
    ///
    /// # Note
    /// - A read that gives `values` reads the ones in the index's file once it's done.
    fn new(values: bool) -> Self {
        Self {
            position: ScanPosition::default(),
            stored: values.then(Vec::default),
            pins: Vec::default(),
            writes_version: None,
        }
    }
}

impl<'a, I: Index> ReadState<'a, I> {
    //! Versions

    /// Resets the read if the transaction's writes changed since the read started.
    fn sync_writes(&mut self, writes_version: u64) {
        if self
            .writes_version
            .is_some_and(|seen| seen != writes_version)
        {
            self.position = ScanPosition::default();
            if let Some(stored) = &mut self.stored {
                stored.clear();
            }
            self.pins.clear();
        }
        self.writes_version = Some(writes_version);
    }

    /// Checks whether the read pinned the `version` last, so it reads on as of it.
    fn is_pinned_at(&self, version: u64) -> bool {
        self.pins.last().is_some_and(|pin| pin.version() == version)
    }

    /// Pins the current version of the `index` of the `store`, which a part of the read was at.
    ///
    /// # Note
    /// - The `index` is the store's index, under a lock.
    fn pin(&mut self, store: &'a IndexStore<I>, index: &I) {
        self.pins.push(PinnedVersion::new(store, index));
    }
}

impl<'a, I: Index> ReadState<'a, I> {
    //! Values

    /// Adds the `stored` values that a part of the read found, if the read gives values.
    ///
    /// # Note
    /// - It gives whether it added one, which a pin has to keep in the file.
    fn add(&mut self, stored: Vec<(usize, I::Stored)>) -> bool {
        match &mut self.stored {
            Some(values) if !stored.is_empty() => {
                values.extend(stored);
                true
            }
            _ => false,
        }
    }

    /// Reads the values that the read found in the `file` into the `items` it gave.
    ///
    /// # Note
    /// - The `buffer` function gives the buffer of an item's value.
    ///
    /// # Errors
    /// - The error of a read.
    async fn read_values<T: Send>(
        self,
        file: &I::File,
        items: &mut [T],
        buffer: impl Fn(&mut T) -> &mut Vec<u8> + Send,
    ) -> Result<(), Error> {
        for (index, stored) in self.stored.unwrap_or_default() {
            I::read_value(file, stored, buffer(&mut items[index])).await?;
        }
        drop(self.pins);
        Ok(())
    }
}

impl<M> Merged<M> {
    //! Construction

    /// Creates the [Merged] of a merge that is yet to pass a key.
    fn new() -> Self {
        Self {
            count: 0,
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
    fn pass<'v, S: Copy>(
        &mut self,
        key: &[u8],
        entry: Option<IndexEntry<'v, S>>,
        write: Option<&'v Option<Vec<u8>>>,
        writes: &Writes,
    ) -> Option<IndexValue<'v, S>> {
        let value: Option<IndexValue<S>> = match write {
            Some(write) => write.as_deref().map(IndexValue::Bytes),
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
    fn covered<'k>(
        &'k self,
        start: Bound<&'k [u8]>,
        end: Bound<&'k [u8]>,
        direction: Direction,
    ) -> Option<KeyBounds<'k>> {
        match (&self.last, direction) {
            (None, _) if self.missing.is_some() => None,
            (None, _) => Some((start, end)),
            (Some(last), Direction::Forward) => Some((start, Bound::Included(last))),
            (Some(last), Direction::Reverse) => Some((Bound::Included(last), end)),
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
        committed: impl Iterator<Item = Committed<'k, I::Stored, I::Missing>>,
        written: impl Iterator<Item = Written<'k>>,
        writes: &Writes,
        direction: Direction,
        limit: usize,
        mut visit: impl FnMut(usize, &[u8], IndexValue<I::Stored>),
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
            let entry: Option<IndexEntry<I::Stored>> =
                entry.and_then(Result::ok).map(|(_, entry)| entry);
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
        committed: &mut Peekable<impl Iterator<Item = Committed<'k, I::Stored, I::Missing>>>,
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
    /// - A value in the index's file is given as empty.
    /// - A scan that gives `values` keeps each one in the file, to read it once the scan is done.
    /// - A scan that stops at a part of the index to load goes on after the last key it passed.
    /// - It reads on as of the version it stopped at, so no commit since changes what it gives.
    async fn scan_with(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        values: bool,
        mut visit: impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<ReadState<'_, I>, Error> {
        let mut scan: ReadState<I> = ReadState::new(values);
        if limit == 0 || Bounds::is_empty(start, end) {
            return Ok(scan);
        }
        let attempt = || self.scan_on(start, end, direction, limit, &mut scan, &mut visit);
        self.store.retry(self.file, attempt).await?;
        Ok(scan)
    }

    /// Scans on from where the `scan` got, as [IndexTransaction::scan_with] does.
    ///
    /// # Note
    /// - The part of the range it covered is added to the reads, and the scan moves past it.
    /// - A scan that hit its limit only depends on the keys up to the last one it gave.
    /// - It reads as of the version that [IndexTransaction::validate_for] leaves the reads at.
    /// - It pins that version if it stops or finds a value in the file, unless the scan pinned it.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the part of the index the scan stopped at.
    fn scan_on<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        direction: Direction,
        limit: usize,
        scan: &mut ReadState<'a, I>,
        visit: &mut impl FnMut(usize, &[u8], &[u8]),
    ) -> Result<(), ReadStop<I::Missing>> {
        let mut guard: MutexGuard<AccessSet> = self.access();
        let access: &mut AccessSet = &mut guard;
        if access.conflicted {
            return Err(ReadStop::Failed(Error::Conflict));
        }
        scan.sync_writes(access.writes_version);
        let index: IndexRead<I> = self.store.read();
        let had_later: bool = access.later.is_some();
        let is_pinned: bool = self.validate_for(access, &*index, index.recent(), scan)?;
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) = scan.position.rest(start, end, direction);
        let committed = index.range_at(start, end, direction, access.version);
        let offset: usize = scan.position.count();
        let mut stored: Vec<(usize, I::Stored)> = Vec::default();
        let visit = Self::visit_from(offset, visit, &mut stored);
        let (writes, rest): (&Writes, usize) = (&access.writes, limit - offset);
        let merged: Merged<I::Missing> =
            Self::merge_range(committed, writes, (start, end), direction, rest, visit);
        if self.isolation == Isolation::Serializable
            && !had_later
            && merged.last.is_none()
            && let Some(missing) = merged.missing
        {
            access.later = None;
            return Err(ReadStop::Missing(missing));
        }
        if self.isolation == Isolation::Serializable
            && let Some((start, end)) = merged.covered(start, end, direction)
        {
            access.reads.add_range(start, end);
        }
        scan.position.advance(merged.count, merged.last.as_deref());
        let is_read_later: bool = scan.add(stored) || merged.missing.is_some();
        if is_read_later && !is_pinned {
            scan.pin(self.store, &index);
        }
        merged
            .missing
            .map_or(Ok(()), |missing| Err(ReadStop::Missing(missing)))
    }

    /// Checks that the reads of the `access` still match the `index`, for a part of the `read`.
    ///
    /// # Note
    /// - A read that pinned the version the reads were last checked at reads on as of it instead.
    /// - Else the reads move to the current version of the index, and the part reads as of it.
    /// - It gives whether the part reads as of the read's pin.
    ///
    /// # Errors
    /// - [Error::Conflict] if the reads don't match.
    fn validate_for(
        &self,
        access: &mut AccessSet,
        index: &I,
        recent: &RecentWrites,
        read: &ReadState<'_, I>,
    ) -> Result<bool, Error> {
        if self.isolation == Isolation::Snapshot {
            return Ok(true);
        }
        if access.conflicted {
            return Err(Error::Conflict);
        }
        let is_pinned: bool = read.is_pinned_at(access.version);
        if !is_pinned {
            Self::validate(access, index, recent)?;
        }
        Ok(is_pinned)
    }

    /// Makes the function that the merge of a part of a scan from the `offset` on visits with.
    ///
    /// # Note
    /// - It gives each entry to the `visit` function, with its index in the scan.
    /// - A value in the index's file is given as empty. It goes to the `stored` values instead.
    fn visit_from<'v>(
        offset: usize,
        visit: &'v mut impl FnMut(usize, &[u8], &[u8]),
        stored: &'v mut Vec<(usize, I::Stored)>,
    ) -> impl FnMut(usize, &[u8], IndexValue<I::Stored>) + 'v {
        move |index, key, value| match value {
            IndexValue::Bytes(bytes) => visit(offset + index, key, bytes),
            IndexValue::Stored(value) => {
                visit(offset + index, key, &[]);
                stored.push((offset + index, value));
            }
        }
    }

    /// Merges the `committed` entries with the written keys of the `writes` in the `range`.
    ///
    /// # Note
    /// - It merges in the `direction`, up to the `limit`, as [IndexTransaction::merge] does.
    fn merge_range<'k>(
        committed: impl Iterator<Item = Committed<'k, I::Stored, I::Missing>>,
        writes: &'k Writes,
        (start, end): (Bound<&[u8]>, Bound<&[u8]>),
        direction: Direction,
        limit: usize,
        visit: impl FnMut(usize, &[u8], IndexValue<I::Stored>),
    ) -> Merged<I::Missing> {
        let written = writes.range(start, end);
        match direction {
            Direction::Forward => Self::merge(committed, written, writes, direction, limit, visit),
            Direction::Reverse => {
                Self::merge(committed, written.rev(), writes, direction, limit, visit)
            }
        }
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Many Keys

    /// Reads the values of the `keys` into the `values`, from the key that the `read` got to.
    ///
    /// # Note
    /// - It reads as of the version that [IndexTransaction::validate_for] leaves the reads at.
    /// - It pins that version if it stops or finds a value in the file, unless the read pinned it.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with the part of the index that the read stopped at.
    fn read_many_on<'a>(
        &'a self,
        keys: &[&[u8]],
        values: &mut [Option<Vec<u8>>],
        read: &mut ReadState<'a, I>,
    ) -> Result<(), ReadStop<I::Missing>> {
        let mut guard: MutexGuard<AccessSet> = self.access();
        let access: &mut AccessSet = &mut guard;
        if access.conflicted {
            return Err(ReadStop::Failed(Error::Conflict));
        }
        read.sync_writes(access.writes_version);
        let start: usize = read.position.count();
        if keys[start..]
            .iter()
            .all(|key| access.writes.get(key).is_some())
        {
            for (key, value) in keys[start..].iter().zip(&mut values[start..]) {
                let written: Option<IndexValue<I::Stored>> = access
                    .writes
                    .get(key)
                    .flatten()
                    .map(|bytes| IndexValue::Bytes(bytes));
                let _ = Self::fill(value, written);
            }
            read.position.advance(keys.len() - start, None);
            return Ok(());
        }
        let index: IndexRead<I> = self.store.read();
        let had_later: bool = access.later.is_some();
        let is_pinned: bool = self.validate_for(access, &*index, index.recent(), read)?;
        let mut stored: Vec<(usize, I::Stored)> = Vec::default();
        let record_reads: bool = self.isolation == Isolation::Serializable;
        let stop: Option<(usize, I::Missing)> = Self::read_keys(
            access,
            &*index,
            keys,
            values,
            start,
            record_reads,
            &mut stored,
        );
        let end: usize = stop.as_ref().map_or(keys.len(), |(end, _)| *end);
        if record_reads
            && !had_later
            && end == 0
            && let Some((_, missing)) = stop
        {
            access.later = None;
            return Err(ReadStop::Missing(missing));
        }
        read.position.advance(end - start, None);
        let is_read_later: bool = read.add(stored) || stop.is_some();
        if is_read_later && !is_pinned {
            read.pin(self.store, &index);
        }
        stop.map_or(Ok(()), |(_, missing)| Err(ReadStop::Missing(missing)))
    }

    /// Reads the values of the `keys` from the `start` on into the `values`, as of the version.
    ///
    /// # Note
    /// - The version is the one of the `access`, which each key is added to the reads of.
    /// - A value in the file of the `index` is left empty, and added to the `stored` values.
    /// - It stops at a part of the index to load, and gives it with the index of its key.
    fn read_keys(
        access: &mut AccessSet,
        index: &I,
        keys: &[&[u8]],
        values: &mut [Option<Vec<u8>>],
        start: usize,
        record_reads: bool,
        stored: &mut Vec<(usize, I::Stored)>,
    ) -> Option<(usize, I::Missing)> {
        let mut rest = keys.iter().zip(values).enumerate().skip(start);
        rest.find_map(|(number, (key, value))| {
            let found: Option<IndexValue<I::Stored>> =
                match Self::value_of(access, index, key, record_reads) {
                    Ok(found) => found,
                    Err(missing) => return Some((number, missing)),
                };
            stored.extend(Self::fill(value, found).map(|stored| (number, stored)));
            None
        })
    }

    /// Gets the value of the `key` as of the version of the `access`.
    ///
    /// # Note
    /// - A key that the transaction wrote has what was written to it.
    /// - Else the value is the one in the `index`, and the key is added to the reads if enabled.
    ///
    /// # Errors
    /// - The part of the index that the key is in, if it's yet to be loaded.
    fn value_of<'v>(
        access: &'v mut AccessSet,
        index: &'v I,
        key: &[u8],
        record_reads: bool,
    ) -> Result<Option<IndexValue<'v, I::Stored>>, I::Missing> {
        if let Some(written) = access.writes.get(key) {
            return Ok(written.map(|written| IndexValue::Bytes(written)));
        }
        let entry: Option<IndexEntry<I::Stored>> = index.get_at(key, access.version)?;
        if record_reads {
            access.reads.add_key(key);
        }
        Ok(entry.map(|entry| entry.value))
    }

    /// Sets the `value` buffer to the `found` value. A key without a value gets no buffer.
    ///
    /// # Note
    /// - A value in the index's file is left empty, and given as where it is.
    fn fill(
        value: &mut Option<Vec<u8>>,
        found: Option<IndexValue<I::Stored>>,
    ) -> Option<I::Stored> {
        let (bytes, stored): (&[u8], Option<I::Stored>) = match found {
            Some(IndexValue::Bytes(bytes)) => (bytes, None),
            Some(IndexValue::Stored(stored)) => (&[], Some(stored)),
            None => {
                *value = None;
                return None;
            }
        };
        Buffers::set_bytes(value.get_or_insert_default(), Some(bytes));
        stored
    }
}

impl<I: Index> IndexTransaction<'_, I> {
    //! Commit

    /// Commits the transaction, and hands its writes to a log before they apply.
    ///
    /// # Note
    /// - The `encode` makes the commit's record from its deleted ranges and its written keys.
    /// - The `append` gets the commit's sequence number and its record.
    /// - The record is encoded before the index is locked, unless it has stamped keys.
    /// - So the lock is held while the record gets its sequence number, and not while it's encoded.
    /// - A commit that wrote nothing isn't logged, and gets the sequence number it saw last.
    /// - The parts of the index that the commit needs are loaded first.
    ///
    /// # Errors
    /// - [Error::Conflict] if it conflicts with another transaction.
    /// - The error of the `append`, in which case the commit doesn't happen.
    /// - The error of a load, in which case the commit doesn't happen.
    pub(crate) async fn commit_logged<R>(
        self,
        encode: impl Fn(&[KeyRange], &KeyWrites) -> R,
        append: impl FnMut(u64, R) -> Result<(), Error>,
    ) -> Result<u64, Error> {
        let (store, isolation, file, snapshot): (
            &IndexStore<I>,
            Isolation,
            &I::File,
            Option<PinnedVersion<'_, I>>,
        ) = (self.store, self.isolation, self.file, self.snapshot);
        drop(snapshot);
        let mut access: AccessSet = self.access.into_inner().expect("transaction lock poisoned");
        if access.conflicted {
            return Err(Error::Conflict);
        }
        if access.writes.is_empty() {
            return Ok(access.version);
        }
        let mut log: CommitLog<R, _, _> = CommitLog {
            record: None,
            encode,
            append,
        };
        if let Some((ranges, keys)) = access.writes.unsequenced_parts() {
            log.record = Some((log.encode)(&ranges, keys));
        }
        let attempt = || Self::try_commit(store, isolation, &mut access, &mut log);
        store.retry(file, attempt).await
    }

    /// Commits the writes of the `access` to the `store`, and hands them to the `log` first.
    ///
    /// # Note
    /// - The `log` encodes the record, unless it was encoded before, then appends it.
    /// - Under `Serializable`, a transaction that read nothing has nothing to check.
    /// - Under `Snapshot`, writes conflict with any commit after the snapshot that touched them.
    /// - The keys it writes are kept for the other transactions that read, to check against.
    /// - Its own hold on the writes of the later commits is dropped, so it keeps no keys itself.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with a part of the index that the commit needs, to load first.
    fn try_commit<R, E, A>(
        store: &IndexStore<I>,
        isolation: Isolation,
        access: &mut AccessSet,
        log: &mut CommitLog<R, E, A>,
    ) -> Result<u64, ReadStop<I::Missing>>
    where
        E: Fn(&[KeyRange], &KeyWrites) -> R,
        A: FnMut(u64, R) -> Result<(), Error>,
    {
        if access.conflicted {
            return Err(ReadStop::Failed(Error::Conflict));
        }
        let snapshot_writes: Option<Reads> = match isolation {
            Isolation::Serializable => {
                if let Some(later) = &access.later {
                    match later.check(&access.reads) {
                        Some(later) => access.later = Some(later),
                        None => {
                            access.later = None;
                            access.conflicted = true;
                            return Err(ReadStop::Failed(Error::Conflict));
                        }
                    }
                }
                None
            }
            Isolation::Snapshot => {
                if !access.writes.has_stamped() {
                    let writes: Reads = access.writes.conflict_set(None);
                    if let Some(later) = &access.later {
                        match later.check(&writes) {
                            Some(later) => access.later = Some(later),
                            None => {
                                access.later = None;
                                access.conflicted = true;
                                return Err(ReadStop::Failed(Error::Conflict));
                            }
                        }
                    }
                    Some(writes)
                } else {
                    None
                }
            }
        };
        let mut index: IndexWrite<I> = store.write();
        let sequence: u64 = index.version() + 1;
        match isolation {
            Isolation::Serializable => {
                if access.later.is_some() {
                    Self::validate(access, &*index, index.recent())?;
                }
            }
            Isolation::Snapshot => {
                if let Some(later) = &access.later {
                    let checked: Option<Arc<LaterWrites>> = match &snapshot_writes {
                        Some(writes) => later.check(writes),
                        None => later.check(&access.writes.conflict_set(Some(sequence))),
                    };
                    if checked.is_none() {
                        access.later = None;
                        access.conflicted = true;
                        return Err(ReadStop::Failed(Error::Conflict));
                    }
                    if snapshot_writes.is_some() {
                        access.later = checked;
                    }
                }
            }
        }
        if let Some(missing) = access.writes.missing(&*index, sequence) {
            return Err(ReadStop::Missing(missing));
        }
        let writes: Writes = mem::take(&mut access.writes);
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = writes.into_parts(sequence);
        let record: R = match log.record.take() {
            Some(record) => record,
            None => (log.encode)(&ranges, &keys),
        };
        (log.append)(sequence, record)?;
        access.later = None;
        let (index, recent): (&mut I, &mut RecentWrites) = index.split_mut();
        let written = || Self::written(index, &ranges, &keys);
        recent.add(written);
        store.apply(index, sequence, ranges, keys);
        Ok(sequence)
    }

    /// Gets the keys that a commit to the `index` changes, in key order.
    ///
    /// # Note
    /// - The commit deletes the `ranges`, then writes the `keys`.
    /// - They are the keys in the ranges, the keys that are set, and the deleted keys with a value.
    /// - The index has the parts that the commit needs. See [Index::missing].
    /// - A deleted key in a part that is yet to be loaded would count as changed.
    fn written(index: &I, ranges: &[KeyRange], keys: &KeyWrites) -> Vec<Vec<u8>> {
        let in_ranges = ranges.iter().flat_map(|(start, end)| {
            let start: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
            let end: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
            let entries = index.range(start, end, Direction::Forward);
            entries.map_while(Result::ok).map(|(key, _)| key.to_vec())
        });
        let is_changed = |(key, value): &(&Vec<u8>, &Option<Vec<u8>>)| {
            value.is_some() || !matches!(index.get(key), Ok(None))
        };
        let changed = keys.iter().filter(is_changed).map(|(key, _)| key.clone());
        let mut written: Vec<Vec<u8>> = in_ranges.chain(changed).collect();
        written.sort();
        written.dedup();
        written
    }
}

impl<I: Index> Get for IndexTransaction<'_, I> {
    async fn get_into(&self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
        self.read(key, Some(value)).await
    }
}

impl<I: Index> GetMany for IndexTransaction<'_, I> {
    async fn get_many_into(
        &self,
        keys: &[&[u8]],
        values: &mut Vec<Option<Vec<u8>>>,
    ) -> Result<(), Error> {
        values.resize(keys.len(), None);
        if keys.is_empty() {
            return Ok(());
        }
        let mut read: ReadState<I> = ReadState::new(true);
        let attempt = || self.read_many_on(keys, values, &mut read);
        self.store.retry(self.file, attempt).await?;
        read.read_values(self.file, values, Option::get_or_insert_default)
            .await
    }
}

impl<I: Index> Exists for IndexTransaction<'_, I> {
    async fn exists(&self, key: &[u8]) -> Result<bool, Error> {
        self.read(key, None).await
    }
}

impl<I: Index> Set for IndexTransaction<'_, I> {
    async fn set(&self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        let mut access: MutexGuard<AccessSet> = self.access();
        access.writes.add_set(key, value);
        access.writes_version += 1;
        Ok(())
    }
}

impl<I: Index> SetStamped for IndexTransaction<'_, I> {
    type Output = ();

    async fn set_stamped(&self, prefix: &[u8], suffix: &[u8], value: &[u8]) -> Result<(), Error> {
        self.access().writes.add_set_stamped(prefix, suffix, value);
        Ok(())
    }
}

impl<I: Index> Delete for IndexTransaction<'_, I> {
    async fn delete(&self, key: &[u8]) -> Result<(), Error> {
        let mut access: MutexGuard<AccessSet> = self.access();
        access.writes.add_delete(key);
        access.writes_version += 1;
        Ok(())
    }
}

impl<I: Index> DeleteRange for IndexTransaction<'_, I> {
    async fn delete_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<(), Error> {
        if !Bounds::is_empty(start, end) {
            let mut access: MutexGuard<AccessSet> = self.access();
            access.writes.add_delete_range(start, end);
            access.writes_version += 1;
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
        let scan: ReadState<I> = self
            .scan_with(start, end, direction, limit, true, |index, key, value| {
                Buffers::set_entry(entries, index, key, value)
            })
            .await?;
        entries.truncate(scan.position.count());
        scan.read_values(self.file, entries, |entry| &mut entry.1)
            .await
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
        let scan: ReadState<I> = self
            .scan_with(start, end, direction, limit, false, |index, key, _| {
                Buffers::set_key(keys, index, key)
            })
            .await?;
        keys.truncate(scan.position.count());
        Ok(())
    }
}

impl<I: Index> CountRange for IndexTransaction<'_, I> {
    async fn count_range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<u64, Error> {
        let scan: ReadState<I> = self
            .scan_with(
                start,
                end,
                Direction::Forward,
                usize::MAX,
                false,
                |_, _, _| {},
            )
            .await?;
        Ok(scan.position.count() as u64)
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
        let mark: usize = access.writes.mark();
        access.savepoints.push((savepoint, mark));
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
        let mark: usize = access.savepoints[index].1;
        access.savepoints.truncate(index + 1);
        access.writes.rollback(mark);
        access.writes_version += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryIndex;
    use crate::store::suite::block_on;
    use std::sync::Weak;

    /// Begins a transaction on the `store`.
    fn begin(store: &IndexStore<MemoryIndex>) -> IndexTransaction<'_, MemoryIndex> {
        store.begin(Isolation::Serializable, &())
    }

    /// Commits the `transaction`.
    fn commit(transaction: IndexTransaction<MemoryIndex>) -> Result<u64, Error> {
        block_on(transaction.commit_logged(|_, _| (), |_, ()| Ok(())))
    }

    /// Commits a transaction on the `store` that sets the `key`, or deletes it without a `value`.
    fn write(store: &IndexStore<MemoryIndex>, key: &[u8], value: Option<&[u8]>) {
        let transaction: IndexTransaction<MemoryIndex> = begin(store);
        let written: Result<(), Error> = match value {
            Some(value) => block_on(transaction.set(key, value)),
            None => block_on(transaction.delete(key)),
        };
        assert_eq!(written, Ok(()));
        assert!(commit(transaction).is_ok());
    }

    /// Begins a transaction on the `store` that reads the key `a` and scans from `m` to `p`.
    fn begin_with_reads(store: &IndexStore<MemoryIndex>) -> IndexTransaction<'_, MemoryIndex> {
        let transaction: IndexTransaction<MemoryIndex> = begin(store);
        let (start, end): (Bound<&[u8]>, Bound<&[u8]>) =
            (Bound::Included(b"m"), Bound::Included(b"p"));
        assert_eq!(block_on(transaction.get(b"a")), Ok(None));
        assert_eq!(block_on(transaction.count_range(start, end)), Ok(1));
        transaction
    }

    #[test]
    fn a_commit_that_changes_no_key_that_was_read_isnt_a_conflict() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        write(&store, b"n", Some(b"1"));
        let transaction: IndexTransaction<MemoryIndex> = begin_with_reads(&store);
        let other: IndexTransaction<MemoryIndex> = begin(&store);
        assert_eq!(block_on(other.delete(b"a")), Ok(()));
        assert_eq!(block_on(other.delete(b"o")), Ok(()));
        let empty: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Included(b"b"), Bound::Excluded(b"n"));
        assert_eq!(block_on(other.delete_range(empty.0, empty.1)), Ok(()));
        assert_eq!(block_on(other.set(b"q", b"1")), Ok(()));
        assert!(commit(other).is_ok());
        assert_eq!(block_on(transaction.get(b"q")), Ok(Some(b"1".to_vec())));
        write(&store, b"r", Some(b"1"));
        assert_eq!(block_on(transaction.get(b"r")), Ok(Some(b"1".to_vec())));
        assert_eq!(block_on(transaction.set(b"z", b"1")), Ok(()));
        assert!(commit(transaction).is_ok());
    }

    #[test]
    fn a_commit_that_wrote_a_key_that_was_read_is_a_conflict() {
        let all: (Bound<&[u8]>, Bound<&[u8]>) = (Bound::Unbounded, Bound::Unbounded);
        let test_cases: &[&str] = &[
            "set a",
            "set and delete a",
            "set n again",
            "set o",
            "delete n",
            "delete all",
        ];
        for name in test_cases {
            let store: IndexStore<MemoryIndex> = IndexStore::default();
            write(&store, b"n", Some(b"1"));
            let transaction: IndexTransaction<MemoryIndex> = begin_with_reads(&store);
            match *name {
                "set a" => write(&store, b"a", Some(b"1")),
                "set and delete a" => {
                    write(&store, b"a", Some(b"1"));
                    write(&store, b"a", None);
                }
                "set n again" => write(&store, b"n", Some(b"1")),
                "set o" => write(&store, b"o", Some(b"1")),
                "delete n" => write(&store, b"n", None),
                _ => {
                    let other: IndexTransaction<MemoryIndex> = begin(&store);
                    assert_eq!(block_on(other.delete_range(all.0, all.1)), Ok(()));
                    assert!(commit(other).is_ok());
                }
            }
            assert_eq!(
                block_on(transaction.get(b"z")),
                Err(Error::Conflict),
                "commit: {name}"
            );
            assert_eq!(block_on(transaction.set(b"z", b"1")), Ok(()));
            assert_eq!(commit(transaction), Err(Error::Conflict), "commit: {name}");
        }
    }

    /// Gets the number of commits whose keys are kept after the `point`, if it's still held.
    fn kept_after(point: &Weak<LaterWrites>) -> Option<usize> {
        point.upgrade().map(|later| later.commits())
    }

    #[test]
    fn a_commits_keys_are_kept_while_a_transaction_that_read_is_yet_to_check_them() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let transaction: IndexTransaction<MemoryIndex> = begin(&store);
        let point: Weak<LaterWrites> = Arc::downgrade(&store.read().recent().later());
        write(&store, b"a", Some(b"1"));
        assert_eq!(kept_after(&point), Some(0));
        assert_eq!(block_on(transaction.get(b"a")), Ok(Some(b"1".to_vec())));
        write(&store, b"b", Some(b"1"));
        write(&store, b"c", Some(b"1"));
        assert_eq!(kept_after(&point), Some(2));
        assert_eq!(block_on(transaction.get(b"b")), Ok(Some(b"1".to_vec())));
        assert_eq!(kept_after(&point), None);
        let point: Weak<LaterWrites> = Arc::downgrade(&store.read().recent().later());
        write(&store, b"d", Some(b"1"));
        assert_eq!(kept_after(&point), Some(1));
        drop(transaction);
        assert_eq!(kept_after(&point), None);
    }

    #[test]
    fn a_commit_keeps_no_keys_for_its_own_transaction() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let point: Weak<LaterWrites> = Arc::downgrade(&store.read().recent().later());
        let transaction: IndexTransaction<MemoryIndex> = begin(&store);
        assert_eq!(block_on(transaction.get(b"a")), Ok(None));
        assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
        assert!(commit(transaction).is_ok());
        assert_eq!(kept_after(&point), Some(0));
    }

    #[test]
    fn a_conflicted_transaction_releases_its_later_writes() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let transaction: IndexTransaction<MemoryIndex> = begin(&store);
        let point: Weak<LaterWrites> = Arc::downgrade(&store.read().recent().later());
        assert_eq!(block_on(transaction.get(b"a")), Ok(None));
        write(&store, b"a", Some(b"1"));
        assert_eq!(kept_after(&point), Some(1));
        assert_eq!(block_on(transaction.get(b"b")), Err(Error::Conflict));
        assert_eq!(kept_after(&point), None);
        assert_eq!(block_on(transaction.set(b"c", b"1")), Ok(()));
        assert_eq!(commit(transaction), Err(Error::Conflict));
    }

    #[test]
    fn get_many_of_own_writes_holds_no_later_writes() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let point: Weak<LaterWrites> = Arc::downgrade(&store.read().recent().later());
        let transaction: IndexTransaction<MemoryIndex> = begin(&store);
        assert_eq!(block_on(transaction.set(b"a", b"1")), Ok(()));
        assert_eq!(block_on(transaction.delete(b"b")), Ok(()));
        assert_eq!(
            block_on(transaction.get_many(&[b"a", b"b"])),
            Ok(vec![Some(b"1".to_vec()), None])
        );
        write(&store, b"c", Some(b"2"));
        assert_eq!(kept_after(&point), Some(0));
    }

    #[test]
    fn savepoints_from_different_stores_do_not_collide() {
        let first: IndexStore<MemoryIndex> = IndexStore::default();
        let second: IndexStore<MemoryIndex> = IndexStore::default();
        let tx_a: IndexTransaction<MemoryIndex> = begin(&first);
        let tx_b: IndexTransaction<MemoryIndex> = begin(&second);
        let sp_a: Savepoint = tx_a.savepoint();
        let sp_b: Savepoint = tx_b.savepoint();
        assert_ne!(sp_a, sp_b);
        assert_eq!(tx_a.rollback_to(sp_b), Err(Error::UnknownSavepoint));
        assert_eq!(tx_b.rollback_to(sp_a), Err(Error::UnknownSavepoint));
    }

    #[test]
    fn commit_detects_earlier_conflict_without_locking_the_index() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let transaction: IndexTransaction<MemoryIndex> = begin(&store);
        assert_eq!(block_on(transaction.get(b"a")), Ok(None));
        assert_eq!(block_on(transaction.set(b"b", b"1")), Ok(()));
        write(&store, b"a", Some(b"1"));
        let _guard = store.read();
        let result: Result<u64, Error> =
            std::thread::scope(|scope| scope.spawn(|| commit(transaction)).join().unwrap());
        assert_eq!(result, Err(Error::Conflict));
    }

    #[test]
    fn idle_reader_conflicts_when_later_writes_exceed_budget() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        store.write().split_mut().1.set_max_bytes(256);
        let idle: IndexTransaction<MemoryIndex> = begin(&store);
        assert_eq!(block_on(idle.get(b"a")), Ok(None));
        for i in 0u8..20 {
            let key: Vec<u8> = vec![b'k', i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            write(&store, &key, Some(b"1"));
        }
        assert!(store.read().recent().retained_bytes() <= 256);
        assert_eq!(block_on(idle.get(b"z")), Err(Error::Conflict));
        assert_eq!(block_on(idle.set(b"z", b"1")), Ok(()));
        assert_eq!(commit(idle), Err(Error::Conflict));
    }

    #[test]
    fn conflicted_transaction_with_empty_writes_still_fails_commit() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let transaction: IndexTransaction<MemoryIndex> = begin(&store);
        let savepoint: Savepoint = transaction.savepoint();
        assert_eq!(block_on(transaction.get(b"a")), Ok(None));
        assert_eq!(block_on(transaction.set(b"b", b"1")), Ok(()));
        assert_eq!(transaction.rollback_to(savepoint), Ok(()));
        write(&store, b"a", Some(b"1"));
        assert_eq!(block_on(transaction.get(b"c")), Err(Error::Conflict));
        assert_eq!(commit(transaction), Err(Error::Conflict));
    }
}
