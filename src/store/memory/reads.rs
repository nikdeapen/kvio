use crate::memory::State;
use std::collections::BTreeMap;
use std::ops::Bound;

/// What a [MemoryTransaction](crate::memory::MemoryTransaction) read from the store.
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

    /// Checks whether the reads still match the `state`.
    pub(super) fn is_match(&self, state: &State) -> bool {
        let keys_match: bool = self
            .keys
            .iter()
            .all(|(key, version)| state.get(key).map(|entry| entry.version) == *version);
        keys_match && self.ranges.iter().all(|range| range.is_match(state))
    }
}

impl RangeRead {
    //! Validation

    /// Checks whether the range still has the same entries in the `state`.
    fn is_match(&self, state: &State) -> bool {
        let start: Bound<&[u8]> = self.start.as_ref().map(Vec::as_slice);
        let end: Bound<&[u8]> = self.end.as_ref().map(Vec::as_slice);
        let seen = self
            .entries
            .iter()
            .map(|(key, version)| (key.as_slice(), *version));
        state
            .range(start, end)
            .map(|(key, entry)| (key.as_slice(), entry.version))
            .eq(seen)
    }
}
