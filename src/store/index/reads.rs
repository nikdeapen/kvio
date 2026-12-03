use crate::{Direction, Error, Index, IndexEntry, ReadStop};
use std::collections::BTreeMap;
use std::ops::Bound;

/// What an [IndexTransaction](crate::IndexTransaction) read from the store.
#[derive(Debug, Default)]
pub(super) struct Reads {
    /// The version of each key read. A missing key has no version.
    keys: BTreeMap<Vec<u8>, Option<u64>>,

    ranges: Vec<RangeRead>,
}

/// The part of a range that a scan covered.
#[derive(Debug)]
struct RangeRead {
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,

    /// The key and version of each committed entry in the range, in key order.
    entries: Vec<(Vec<u8>, u64)>,
}

impl Reads {
    //! Add

    /// Adds the read of the `key`, unless the key was read before.
    pub(super) fn add_key(&mut self, key: &[u8], version: Option<u64>) {
        if !self.keys.contains_key(key) {
            self.keys.insert(key.to_vec(), version);
        }
    }

    /// Adds the read of the range between the `start` and the `end`.
    ///
    /// # Note
    /// - The `entries` are in key order.
    pub(super) fn add_range(
        &mut self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        entries: Vec<(Vec<u8>, u64)>,
    ) {
        self.ranges.push(RangeRead {
            start,
            end,
            entries,
        });
    }
}

impl Reads {
    //! Validation

    /// Checks that the reads, made at the `version`, still match the `index`.
    ///
    /// # Note
    /// - A key that changed and changed back still conflicts, unless it was missing both times.
    ///
    /// # Errors
    /// - [Error::Conflict] if a commit since changed a key or range that was read.
    /// - [ReadStop::Missing] with a part of the index that a read is in, if it's yet to be loaded.
    pub(super) fn validate<I: Index>(
        &self,
        version: u64,
        index: &I,
    ) -> Result<(), ReadStop<I::Missing>> {
        if version == index.version() || self.is_match(index).map_err(ReadStop::Missing)? {
            Ok(())
        } else {
            Err(ReadStop::Failed(Error::Conflict))
        }
    }

    /// Checks whether the reads still match the `index`.
    ///
    /// # Errors
    /// - A part of the index that a read is in, if it's yet to be loaded.
    fn is_match<I: Index>(&self, index: &I) -> Result<bool, I::Missing> {
        for (key, version) in &self.keys {
            let entry: Option<IndexEntry<I::Stored>> = index.get(key)?;
            if entry.map(|entry| entry.version) != *version {
                return Ok(false);
            }
        }
        for range in &self.ranges {
            if !range.is_match(index)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl RangeRead {
    //! Validation

    /// Checks whether the range still has the same entries in the `index`.
    ///
    /// # Errors
    /// - A part of the index that the range is in, if it's yet to be loaded.
    fn is_match<I: Index>(&self, index: &I) -> Result<bool, I::Missing> {
        let start: Bound<&[u8]> = self.start.as_ref().map(Vec::as_slice);
        let end: Bound<&[u8]> = self.end.as_ref().map(Vec::as_slice);
        let mut seen = self.entries.iter();
        for found in index.range(start, end, Direction::Forward) {
            let (key, entry): (&[u8], IndexEntry<I::Stored>) = found?;
            let is_seen =
                |(seen, version): &(Vec<u8>, u64)| seen == key && *version == entry.version;
            if !seen.next().is_some_and(is_seen) {
                return Ok(false);
            }
        }
        Ok(seen.next().is_none())
    }
}
