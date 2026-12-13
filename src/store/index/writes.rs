use crate::{Bounds, Index};
use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds};

/// The bounds of a range of keys.
pub(crate) type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// The value written to each key. A deleted key has no value.
pub(crate) type KeyWrites = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// What an [IndexTransaction](crate::IndexTransaction) wrote, to apply on commit.
///
/// # Note
/// - A written key is newer than every deleted range that holds it.
/// - A stamped key isn't known until the commit, so it is kept apart from the written keys.
#[derive(Clone, Debug, Default)]
pub(super) struct Writes {
    keys: KeyWrites,
    ranges: Vec<KeyRange>,
    stamped: Vec<StampedWrite>,

    /// The number of stamped writes that came before the last single-key write to each key.
    after_stamped: BTreeMap<Vec<u8>, usize>,
}

/// The set of a key that holds the sequence number of the commit.
#[derive(Clone, Debug)]
struct StampedWrite {
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    value: Vec<u8>,

    /// The number of ranges that were deleted before it.
    ranges: usize,
}

impl Writes {
    //! Add

    /// Adds the set of the `key` to the `value`.
    pub(super) fn add_set(&mut self, key: &[u8], value: &[u8]) {
        self.keys.insert(key.to_vec(), Some(value.to_vec()));
        if !self.stamped.is_empty() {
            self.after_stamped.insert(key.to_vec(), self.stamped.len());
        }
    }

    /// Adds the set of a stamped key to the `value`.
    ///
    /// # Note
    /// - The key is the `prefix`, then the sequence number of the commit, then the `suffix`.
    pub(super) fn add_set_stamped(&mut self, prefix: &[u8], suffix: &[u8], value: &[u8]) {
        self.stamped.push(StampedWrite {
            prefix: prefix.to_vec(),
            suffix: suffix.to_vec(),
            value: value.to_vec(),
            ranges: self.ranges.len(),
        });
    }

    /// Adds the delete of the `key`.
    pub(super) fn add_delete(&mut self, key: &[u8]) {
        self.keys.insert(key.to_vec(), None);
        if !self.stamped.is_empty() {
            self.after_stamped.insert(key.to_vec(), self.stamped.len());
        }
    }

    /// Adds the delete of the range between the `start` and the `end`.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    pub(super) fn add_delete_range(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>) {
        debug_assert!(!Bounds::is_empty(start, end));

        let older: Vec<Vec<u8>> = self.range(start, end).map(|(key, _)| key.clone()).collect();
        for key in older {
            self.keys.remove(&key);
            self.after_stamped.remove(&key);
        }
        self.ranges
            .push((start.map(<[u8]>::to_vec), end.map(<[u8]>::to_vec)));
    }
}

impl Writes {
    //! Properties

    /// Checks whether nothing was written.
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.ranges.is_empty() && self.stamped.is_empty()
    }

    /// Checks whether the `key` is in the `range`.
    fn is_in_range(range: &KeyRange, key: &[u8]) -> bool {
        let start: Bound<&[u8]> = range.0.as_ref().map(Vec::as_slice);
        let end: Bound<&[u8]> = range.1.as_ref().map(Vec::as_slice);
        RangeBounds::<[u8]>::contains(&(start, end), key)
    }

    /// Checks whether the `key` is in a deleted range.
    pub(super) fn is_range_deleted(&self, key: &[u8]) -> bool {
        self.ranges
            .iter()
            .any(|range| Self::is_in_range(range, key))
    }

    /// Gets what was written to the `key`.
    ///
    /// # Note
    /// - A key that wasn't written gives nothing. A deleted key gives no value.
    pub(super) fn get(&self, key: &[u8]) -> Option<Option<&Vec<u8>>> {
        match self.keys.get(key) {
            Some(value) => Some(value.as_ref()),
            None if self.is_range_deleted(key) => Some(None),
            None => None,
        }
    }

    /// Gets a part of the `index` to load, which the commit with the `sequence` number needs.
    pub(super) fn missing<I: Index>(&self, index: &I, sequence: u64) -> Option<I::Missing> {
        let stamped: Vec<Vec<u8>> = self
            .stamped
            .iter()
            .map(|stamped| stamped.key(sequence))
            .collect();
        let keys = self.keys.keys().chain(&stamped).map(Vec::as_slice);
        index.missing(&self.ranges, keys)
    }

    /// Gets the written keys between the `start` and the `end`, in key order.
    ///
    /// # Note
    /// - A key that is only in a deleted range isn't one of them.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    pub(super) fn range(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> impl DoubleEndedIterator<Item = (&Vec<u8>, &Option<Vec<u8>>)> {
        self.keys.range::<[u8], _>((start, end))
    }
}

impl Writes {
    //! Commit

    /// Converts the writes to the ranges and keys of the commit with the `sequence` number.
    ///
    /// # Note
    /// - The ranges are deleted first, then the keys are written.
    /// - A stamped key is left out if a range or single-key write after it overrides it.
    pub(super) fn into_parts(mut self, sequence: u64) -> (Vec<KeyRange>, KeyWrites) {
        for (index, stamped) in self.stamped.into_iter().enumerate() {
            let key: Vec<u8> = stamped.key(sequence);
            let is_deleted: bool = self.ranges[stamped.ranges..]
                .iter()
                .any(|range| Self::is_in_range(range, &key));
            let is_overwritten: bool = self
                .after_stamped
                .get(&key)
                .is_some_and(|after| *after > index);
            if !is_deleted && !is_overwritten {
                self.keys.insert(key, Some(stamped.value));
            }
        }
        (self.ranges, self.keys)
    }
}

impl StampedWrite {
    //! Properties

    /// Gets the key, as it is in the commit with the `sequence` number.
    fn key(&self, sequence: u64) -> Vec<u8> {
        let sequence: [u8; 8] = sequence.to_be_bytes();
        [self.prefix.as_slice(), &sequence, self.suffix.as_slice()].concat()
    }
}
