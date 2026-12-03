use crate::{Direction, Error, Index, IndexEntry, KeyRange, KeyWrites};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::iter;
use std::ops::Bound;

/// The committed entries of a [MemoryStore](crate::memory::MemoryStore), in a map.
///
/// # Note
/// - It has no file, so no part of it is ever missing.
#[derive(Debug, Default)]
pub(crate) struct MemoryIndex {
    version: u64,
    entries: BTreeMap<Vec<u8>, Entry>,
}

/// A committed value.
#[derive(Debug)]
struct Entry {
    version: u64,
    value: Vec<u8>,
}

impl Entry {
    //! Properties

    /// Gets the entry as an [IndexEntry].
    fn to_index_entry(&self) -> IndexEntry<'_> {
        IndexEntry {
            version: self.version,
            value: &self.value,
        }
    }
}

impl Index for MemoryIndex {
    type File = ();
    type Missing = Infallible;
    type Loaded = Infallible;

    fn version(&self) -> u64 {
        self.version
    }

    fn get(&self, key: &[u8]) -> Result<Option<IndexEntry<'_>>, Infallible> {
        Ok(self.entries.get(key).map(Entry::to_index_entry))
    }

    fn range<'a>(
        &'a self,
        start: Bound<&'a [u8]>,
        end: Bound<&'a [u8]>,
        direction: Direction,
    ) -> impl Iterator<Item = Result<(&'a [u8], IndexEntry<'a>), Infallible>> {
        let mut entries = self.entries.range::<[u8], _>((start, end));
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

    fn add_loaded(&mut self, loaded: Infallible) {
        match loaded {}
    }

    fn apply(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        debug_assert_eq!(sequence, self.version + 1);

        self.version = sequence;
        self.delete_ranges(ranges);
        self.write_keys(keys);
    }
}

impl MemoryIndex {
    //! Commit

    /// Deletes the keys in each of the `ranges`.
    fn delete_ranges(&mut self, ranges: Vec<KeyRange>) {
        for range in ranges {
            let deleted: Vec<Vec<u8>> = self
                .entries
                .range(range)
                .map(|(key, _)| key.clone())
                .collect();
            for key in deleted {
                self.entries.remove(&key);
            }
        }
    }

    /// Writes each of the `keys` at the current version. A key without a value is deleted.
    fn write_keys(&mut self, keys: KeyWrites) {
        for (key, value) in keys {
            match value {
                Some(value) => {
                    let entry: Entry = Entry {
                        version: self.version,
                        value,
                    };
                    self.entries.insert(key, entry);
                }
                None => {
                    self.entries.remove(&key);
                }
            }
        }
    }
}
