use crate::{Direction, Error, Index, IndexEntry, IndexValue, KeyRange, KeyWrites};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::iter;
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard};

/// The committed entries of a [MemoryStore](crate::memory::MemoryStore), in a map.
///
/// # Note
/// - It has no file, so no part of it is ever missing.
/// - Pinned versions retain copy-on-write snapshots of `entries` until unpinned.
#[derive(Debug, Default)]
pub(crate) struct MemoryIndex {
    version: u64,
    entries: Arc<BTreeMap<Vec<u8>, Entry>>,
    pinned: BTreeMap<u64, Arc<BTreeMap<Vec<u8>, Entry>>>,
    pins: Mutex<BTreeMap<u64, usize>>,
}

/// A committed value.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    version: u64,
    value: Vec<u8>,
}

impl Entry {
    //! Properties

    /// Gets the value bytes.
    pub(super) fn value(&self) -> &[u8] {
        &self.value
    }

    /// Gets the entry as an [IndexEntry].
    fn to_index_entry(&self) -> IndexEntry<'_, Infallible> {
        IndexEntry {
            version: self.version,
            value: IndexValue::Bytes(&self.value),
        }
    }
}

impl MemoryIndex {
    //! Snapshots

    /// Gets the version and a shared handle to the current entries in O(1) time.
    pub(super) fn snapshot(&self) -> (u64, Arc<BTreeMap<Vec<u8>, Entry>>) {
        (self.version, self.entries.clone())
    }

    /// Gets the entries map as of the current or a pinned `version`.
    fn entries_at(&self, version: u64) -> &BTreeMap<Vec<u8>, Entry> {
        if version == self.version {
            &self.entries
        } else {
            self.pinned
                .get(&version)
                .expect("read version must be current or pinned")
        }
    }
}

impl Index for MemoryIndex {
    type File = ();
    type Missing = Infallible;
    type Loaded = Infallible;
    type Stored = Infallible;

    fn version(&self) -> u64 {
        self.version
    }

    fn get_at(
        &self,
        key: &[u8],
        version: u64,
    ) -> Result<Option<IndexEntry<'_, Infallible>>, Infallible> {
        Ok(self.entries_at(version).get(key).map(Entry::to_index_entry))
    }

    fn range_at<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
        version: u64,
    ) -> impl Iterator<Item = Result<(&'a [u8], IndexEntry<'a, Infallible>), Infallible>> {
        let mut entries = self.entries_at(version).range::<[u8], _>((start, end));
        let next = move || match direction {
            Direction::Forward => entries.next(),
            Direction::Reverse => entries.next_back(),
        };
        iter::from_fn(next).map(|(key, entry)| Ok((key.as_slice(), entry.to_index_entry())))
    }

    fn missing<'k>(
        &self,
        _ranges: &[KeyRange],
        _keys: impl Iterator<Item = &'k [u8]>,
    ) -> Option<Infallible> {
        None
    }

    async fn load(_file: &(), missing: Infallible) -> Result<Infallible, Error> {
        match missing {}
    }

    fn add_loaded(&mut self, loaded: Infallible) -> Result<(), Error> {
        match loaded {}
    }

    fn use_time(missing: &Infallible) -> u64 {
        match *missing {}
    }

    fn hold(&self, _time: u64) {}

    fn release(&self, _time: u64) -> bool {
        false
    }

    fn trim(&mut self) {}

    fn pin(&self) -> u64 {
        let mut pins: MutexGuard<BTreeMap<u64, usize>> =
            self.pins.lock().expect("memory index pins lock poisoned");
        *pins.entry(self.version).or_default() += 1;
        self.version
    }

    fn unpin(&self, version: u64) {
        let Ok(mut pins) = self.pins.lock() else {
            return;
        };
        let count: &mut usize = pins.get_mut(&version).expect("version must be pinned");
        *count -= 1;
        if *count == 0 {
            pins.remove(&version);
        }
    }

    async fn read_value(
        _file: &(),
        stored: Infallible,
        _buffer: &mut Vec<u8>,
    ) -> Result<(), Error> {
        match stored {}
    }

    fn apply(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        debug_assert_eq!(sequence, self.version + 1);

        {
            let pins: MutexGuard<BTreeMap<u64, usize>> =
                self.pins.lock().expect("memory index pins lock poisoned");
            if pins.contains_key(&self.version) {
                self.pinned
                    .entry(self.version)
                    .or_insert_with(|| self.entries.clone());
            }
            self.pinned.retain(|version, _| pins.contains_key(version));
        }
        self.version = sequence;
        self.delete_ranges(ranges);
        self.write_keys(keys);
    }
}

impl MemoryIndex {
    //! Commit

    /// Deletes the keys in each of the `ranges`.
    fn delete_ranges(&mut self, ranges: Vec<KeyRange>) {
        if ranges.is_empty() {
            return;
        }
        let entries: &mut BTreeMap<Vec<u8>, Entry> = Arc::make_mut(&mut self.entries);
        for range in ranges {
            let deleted: Vec<Vec<u8>> = entries.range(range).map(|(key, _)| key.clone()).collect();
            for key in deleted {
                entries.remove(&key);
            }
        }
    }

    /// Writes each of the `keys` at the current version. A key without a value is deleted.
    fn write_keys(&mut self, keys: KeyWrites) {
        if keys.is_empty() {
            return;
        }
        let entries: &mut BTreeMap<Vec<u8>, Entry> = Arc::make_mut(&mut self.entries);
        for (key, value) in keys {
            match value {
                Some(value) => {
                    let entry: Entry = Entry {
                        version: self.version,
                        value,
                    };
                    entries.insert(key, entry);
                }
                None => {
                    entries.remove(&key);
                }
            }
        }
    }
}
