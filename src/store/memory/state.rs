use crate::Error;
use crate::memory::{KeyRange, KeyWrites, Reads, Writes};
use std::collections::BTreeMap;
use std::ops::Bound;

/// The committed values of a [MemoryStore](crate::memory::MemoryStore).
#[derive(Debug, Default)]
pub(super) struct State {
    version: u64,
    values: BTreeMap<Vec<u8>, Entry>,
}

/// A committed value.
#[derive(Debug)]
pub(super) struct Entry {
    pub(super) version: u64,
    pub(super) value: Vec<u8>,
}

impl State {
    //! Construction

    /// Creates the [State] with the `values`, as of the commit with the `version`.
    ///
    /// # Note
    /// - Each value has the `version`.
    pub(super) fn new(version: u64, values: BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        let entry = |(key, value): (Vec<u8>, Vec<u8>)| (key, Entry { version, value });
        Self {
            version,
            values: values.into_iter().map(entry).collect(),
        }
    }
}

impl State {
    //! Properties

    /// Gets the version of the last commit.
    pub(super) fn version(&self) -> u64 {
        self.version
    }

    /// Gets the entry of the `key`.
    pub(super) fn get(&self, key: &[u8]) -> Option<&Entry> {
        self.values.get(key)
    }

    /// Gets a copy of every key with its value.
    pub(super) fn entries(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.values
            .iter()
            .map(|(key, entry)| (key.clone(), entry.value.clone()))
            .collect()
    }

    /// Gets the entries between the `start` and the `end`, in key order.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    pub(super) fn range(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> impl DoubleEndedIterator<Item = (&Vec<u8>, &Entry)> {
        self.values.range::<[u8], _>((start, end))
    }
}

impl State {
    //! Validation

    /// Checks that the `reads` made at the `version` still match the values.
    ///
    /// # Note
    /// - A key that changed and changed back still conflicts, unless it was missing both times.
    ///
    /// # Errors
    /// - [Error::Conflict] if a commit since changed a key or range that was read.
    pub(super) fn validate(&self, version: u64, reads: &Reads) -> Result<(), Error> {
        if version == self.version || reads.is_match(self) {
            Ok(())
        } else {
            Err(Error::Conflict)
        }
    }
}

impl State {
    //! Commit

    /// Applies the `writes` as one commit, once the `log` takes them.
    ///
    /// # Note
    /// - The `log` gets the commit's sequence number, its deleted ranges and its written keys.
    ///
    /// # Errors
    /// - The error of the `log`, in which case the commit doesn't happen.
    pub(super) fn apply(
        &mut self,
        writes: Writes,
        log: impl FnOnce(u64, &[KeyRange], &KeyWrites) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if writes.is_empty() {
            return Ok(());
        }
        let sequence: u64 = self.version + 1;
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = writes.into_parts(sequence);
        log(sequence, &ranges, &keys)?;
        self.apply_parts(sequence, ranges, keys);
        Ok(())
    }

    /// Applies a commit at the `sequence` number. It deletes the `ranges`, then writes the `keys`.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    pub(super) fn apply_parts(&mut self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        debug_assert_eq!(sequence, self.version + 1);

        self.version = sequence;
        self.delete_ranges(ranges);
        self.write_keys(keys);
    }

    /// Deletes the keys in each of the `ranges`.
    fn delete_ranges(&mut self, ranges: Vec<KeyRange>) {
        for (start, end) in ranges {
            let start: Bound<&[u8]> = start.as_ref().map(Vec::as_slice);
            let end: Bound<&[u8]> = end.as_ref().map(Vec::as_slice);
            let deleted: Vec<Vec<u8>> =
                self.range(start, end).map(|(key, _)| key.clone()).collect();
            for key in deleted {
                self.values.remove(&key);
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
                    self.values.insert(key, entry);
                }
                None => {
                    self.values.remove(&key);
                }
            }
        }
    }
}
