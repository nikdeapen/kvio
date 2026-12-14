use crate::store::index::Reads;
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
/// - Deleted ranges are coalesced so lookups are logarithmic and commits apply disjoint ranges.
/// - An undo log records changes once a savepoint is made, so savepoints take constant time.
#[derive(Debug, Default)]
pub(super) struct Writes {
    keys: KeyWrites,
    ranges: DeletedRanges,
    stamped: Vec<StampedWrite>,

    /// Ranges deleted while at least one stamped write exists, in order.
    stamped_ranges: Vec<KeyRange>,

    /// The number of stamped writes that came before the last single-key write to each key.
    after_stamped: BTreeMap<Vec<u8>, usize>,

    /// Whether mutations are recorded in the undo log for savepoints.
    recording: bool,

    /// Recorded inverse operations, oldest first.
    undo: Vec<Undo>,
}

/// Coalesced deleted ranges kept as disjoint half-open `[first, end)` intervals.
#[derive(Debug, Default)]
struct DeletedRanges {
    /// The first key of each range, with the key it ends before. Without one, it has no end.
    ranges: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

/// The inverse of one insertion into [DeletedRanges].
#[derive(Debug)]
struct RangeUndo {
    inserted: Vec<u8>,
    removed: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// The inverse of one write operation for savepoint rollback.
#[derive(Debug)]
enum Undo {
    /// Restores one key's prior entry and `after_stamped` marker.
    Key {
        key: Vec<u8>,
        value: Option<Option<Vec<u8>>>,
        after_stamped: Option<usize>,
    },

    /// Pops the last stamped write.
    Stamped,

    /// Reverts a range delete and restores the single-key writes it removed.
    Range {
        removed_keys: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        removed_after: Vec<(Vec<u8>, usize)>,
        range: RangeUndo,
        had_stamped_range: bool,
    },
}

/// The set of a key that holds the sequence number of the commit.
#[derive(Debug)]
struct StampedWrite {
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    value: Vec<u8>,

    /// The number of `stamped_ranges` that were deleted before it.
    ranges: usize,
}

impl DeletedRanges {
    //! Properties

    /// Checks whether no range is deleted.
    fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Checks whether the `key` falls inside a deleted range.
    fn contains(&self, key: &[u8]) -> bool {
        let up_to = (Bound::Unbounded, Bound::Included(key));
        let before: Option<(&Vec<u8>, &Option<Vec<u8>>)> =
            self.ranges.range::<[u8], _>(up_to).last();
        before.is_some_and(|(_, end)| end.as_deref().is_none_or(|end| key < end))
    }

    /// Gets the coalesced ranges as [KeyRange] bounds.
    fn key_ranges(&self) -> Vec<KeyRange> {
        self.ranges
            .iter()
            .map(|(first, end)| Self::to_key_range(first.clone(), end.clone()))
            .collect()
    }

    /// Converts the coalesced ranges into [KeyRange] bounds.
    fn into_key_ranges(self) -> Vec<KeyRange> {
        self.ranges
            .into_iter()
            .map(|(first, end)| Self::to_key_range(first, end))
            .collect()
    }

    /// Converts a half-open `[first, end)` interval into a [KeyRange].
    fn to_key_range(first: Vec<u8>, end: Option<Vec<u8>>) -> KeyRange {
        let start: Bound<Vec<u8>> = if first.is_empty() {
            Bound::Unbounded
        } else {
            Bound::Included(first)
        };
        let end: Bound<Vec<u8>> = match end {
            Some(end) => Bound::Excluded(end),
            None => Bound::Unbounded,
        };
        (start, end)
    }

    /// Gets the key right after the `key` in key order.
    fn key_after(key: &[u8]) -> Vec<u8> {
        [key, &[0]].concat()
    }
}

impl DeletedRanges {
    //! Change

    /// Adds the range between `start` and `end`, coalescing overlapping or adjacent ranges.
    fn add(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> RangeUndo {
        let first: Vec<u8> = match start {
            Bound::Unbounded => Vec::default(),
            Bound::Included(start) => start.to_vec(),
            Bound::Excluded(start) => Self::key_after(start),
        };
        let mut end: Option<Vec<u8>> = match end {
            Bound::Unbounded => None,
            Bound::Included(end) => Some(Self::key_after(end)),
            Bound::Excluded(end) => Some(end.to_vec()),
        };
        let up_to = (Bound::Unbounded, Bound::Included(first.as_slice()));
        let first: Vec<u8> = match self.ranges.range::<[u8], _>(up_to).last() {
            Some((start, reach)) if reach.as_ref().is_none_or(|reach| first <= *reach) => {
                start.clone()
            }
            _ => first,
        };
        let last: Bound<&[u8]> = end.as_deref().map_or(Bound::Unbounded, Bound::Included);
        let within = (Bound::Included(first.as_slice()), last);
        let joined: Vec<Vec<u8>> = self
            .ranges
            .range::<[u8], _>(within)
            .map(|(start, _)| start.clone())
            .collect();
        let mut removed: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::with_capacity(joined.len());
        for start in joined {
            if let Some(reach) = self.ranges.remove(&start) {
                end = end.zip(reach.clone()).map(|(end, reach)| end.max(reach));
                removed.push((start, reach));
            }
        }
        self.ranges.insert(first.clone(), end);
        RangeUndo {
            inserted: first,
            removed,
        }
    }

    /// Reverts a previous insertion.
    fn undo(&mut self, undo: RangeUndo) {
        self.ranges.remove(&undo.inserted);
        for (start, end) in undo.removed {
            self.ranges.insert(start, end);
        }
    }
}

impl Writes {
    //! Add

    /// Adds the set of the `key` to the `value`.
    pub(super) fn add_set(&mut self, key: &[u8], value: &[u8]) {
        self.write_key(key, Some(value.to_vec()));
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
            ranges: self.stamped_ranges.len(),
        });
        if self.recording {
            self.undo.push(Undo::Stamped);
        }
    }

    /// Adds the delete of the `key`.
    pub(super) fn add_delete(&mut self, key: &[u8]) {
        self.write_key(key, None);
    }

    /// Writes `value` to `key` and records an undo entry if savepoints are active.
    fn write_key(&mut self, key: &[u8], value: Option<Vec<u8>>) {
        let old_value: Option<Option<Vec<u8>>> = self.keys.insert(key.to_vec(), value);
        let old_after: Option<usize> = if !self.stamped.is_empty() {
            self.after_stamped.insert(key.to_vec(), self.stamped.len())
        } else {
            self.after_stamped.get(key).copied()
        };
        if self.recording {
            self.undo.push(Undo::Key {
                key: key.to_vec(),
                value: old_value,
                after_stamped: old_after,
            });
        }
    }

    /// Adds the delete of the range between the `start` and the `end`.
    ///
    /// # Panics
    /// - If the `start` is after the `end`, or they are equal and both excluded.
    pub(super) fn add_delete_range(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>) {
        debug_assert!(!Bounds::is_empty(start, end));

        let older: Vec<Vec<u8>> = self.range(start, end).map(|(key, _)| key.clone()).collect();
        let mut removed_keys: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::default();
        let mut removed_after: Vec<(Vec<u8>, usize)> = Vec::default();
        for key in older {
            if let Some(value) = self.keys.remove(&key)
                && self.recording
            {
                removed_keys.push((key.clone(), value));
            }
            if let Some(after) = self.after_stamped.remove(&key)
                && self.recording
            {
                removed_after.push((key, after));
            }
        }
        let range: RangeUndo = self.ranges.add(start, end);
        let had_stamped_range: bool = !self.stamped.is_empty();
        if had_stamped_range {
            self.stamped_ranges
                .push((start.map(<[u8]>::to_vec), end.map(<[u8]>::to_vec)));
        }
        if self.recording {
            self.undo.push(Undo::Range {
                removed_keys,
                removed_after,
                range,
                had_stamped_range,
            });
        }
    }
}

impl Writes {
    //! Savepoints

    /// Marks the current write position for a savepoint.
    pub(super) fn mark(&mut self) -> usize {
        self.recording = true;
        self.undo.len()
    }

    /// Reverts all writes made after the `mark`.
    pub(super) fn rollback(&mut self, mark: usize) {
        while self.undo.len() > mark {
            let Some(entry) = self.undo.pop() else {
                break;
            };
            match entry {
                Undo::Key {
                    key,
                    value,
                    after_stamped,
                } => {
                    match value {
                        Some(old) => {
                            self.keys.insert(key.clone(), old);
                        }
                        None => {
                            self.keys.remove(&key);
                        }
                    }
                    match after_stamped {
                        Some(old) => {
                            self.after_stamped.insert(key, old);
                        }
                        None => {
                            self.after_stamped.remove(&key);
                        }
                    }
                }
                Undo::Stamped => {
                    self.stamped.pop();
                }
                Undo::Range {
                    removed_keys,
                    removed_after,
                    range,
                    had_stamped_range,
                } => {
                    if had_stamped_range {
                        self.stamped_ranges.pop();
                    }
                    self.ranges.undo(range);
                    for (key, value) in removed_keys {
                        self.keys.insert(key, value);
                    }
                    for (key, after) in removed_after {
                        self.after_stamped.insert(key, after);
                    }
                }
            }
        }
    }
}

impl Writes {
    //! Properties

    /// Checks whether nothing was written.
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.ranges.is_empty() && self.stamped.is_empty()
    }

    /// Checks whether any stamped write is pending.
    pub(super) fn has_stamped(&self) -> bool {
        !self.stamped.is_empty()
    }

    /// Gets the deleted ranges and the written keys, unless a stamped key needs the sequence number.
    pub(super) fn unsequenced_parts(&self) -> Option<(Vec<KeyRange>, &KeyWrites)> {
        let parts = || (self.ranges.key_ranges(), &self.keys);
        self.stamped.is_empty().then(parts)
    }

    /// Builds a conflict set covering every key and range written, resolving stamped keys if given.
    pub(super) fn conflict_set(&self, sequence: Option<u64>) -> Reads {
        let mut written: Reads = Reads::default();
        for (start, end) in self.ranges.key_ranges() {
            written.add_range(
                start.as_ref().map(Vec::as_slice),
                end.as_ref().map(Vec::as_slice),
            );
        }
        for key in self.keys.keys() {
            written.add_key(key);
        }
        if let Some(sequence) = sequence {
            for (index, stamped) in self.stamped.iter().enumerate() {
                let key: Vec<u8> = stamped.key(sequence);
                let is_deleted: bool = self.stamped_ranges[stamped.ranges..]
                    .iter()
                    .any(|range| Self::is_in_range(range, &key));
                let is_overwritten: bool = self
                    .after_stamped
                    .get(&key)
                    .is_some_and(|after| *after > index);
                if !is_deleted && !is_overwritten {
                    written.add_key(&key);
                }
            }
        }
        written
    }

    /// Checks whether the `key` is in the `range`.
    fn is_in_range(range: &KeyRange, key: &[u8]) -> bool {
        let start: Bound<&[u8]> = range.0.as_ref().map(Vec::as_slice);
        let end: Bound<&[u8]> = range.1.as_ref().map(Vec::as_slice);
        RangeBounds::<[u8]>::contains(&(start, end), key)
    }

    /// Checks whether the `key` is in a deleted range.
    pub(super) fn is_range_deleted(&self, key: &[u8]) -> bool {
        self.ranges.contains(key)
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
        if self.stamped.is_empty() && self.ranges.is_empty() {
            return index.missing(&[], self.keys.keys().map(Vec::as_slice));
        }
        let stamped: Vec<Vec<u8>> = self
            .stamped
            .iter()
            .map(|stamped| stamped.key(sequence))
            .collect();
        let ranges: Vec<KeyRange> = self.ranges.key_ranges();
        let keys = self.keys.keys().chain(&stamped).map(Vec::as_slice);
        index.missing(&ranges, keys)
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
        if !self.stamped.is_empty() {
            for (index, stamped) in self.stamped.into_iter().enumerate() {
                let key: Vec<u8> = stamped.key(sequence);
                let is_deleted: bool = self.stamped_ranges[stamped.ranges..]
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
        }
        let ranges: Vec<KeyRange> = if self.ranges.is_empty() {
            Vec::default()
        } else {
            self.ranges.into_key_ranges()
        };
        (ranges, self.keys)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_ranges_coalesce() {
        let mut writes: Writes = Writes::default();
        writes.add_delete_range(Bound::Included(b"a"), Bound::Excluded(b"d"));
        writes.add_delete_range(Bound::Included(b"c"), Bound::Included(b"f"));
        writes.add_delete_range(Bound::Excluded(b"f"), Bound::Excluded(b"h"));
        assert!(writes.is_range_deleted(b"a"));
        assert!(writes.is_range_deleted(b"f"));
        assert!(writes.is_range_deleted(b"g"));
        assert!(!writes.is_range_deleted(b"h"));
        let (ranges, _): (Vec<KeyRange>, KeyWrites) = writes.into_parts(1);
        assert_eq!(ranges.len(), 1);
    }

    #[test]
    fn rollback_undoes_coalesced_ranges_and_stamped_writes() {
        let mut writes: Writes = Writes::default();
        writes.add_set(b"a", b"1");
        writes.add_delete_range(Bound::Included(b"m"), Bound::Excluded(b"p"));
        let mark: usize = writes.mark();
        writes.add_set(b"a", b"2");
        writes.add_set_stamped(b"log/", b"", b"entry");
        writes.add_delete_range(Bound::Included(b"a"), Bound::Included(b"z"));
        assert_eq!(writes.get(b"a"), Some(None));
        writes.rollback(mark);
        assert_eq!(writes.get(b"a"), Some(Some(&b"1".to_vec())));
        assert!(writes.is_range_deleted(b"n"));
        assert!(!writes.is_range_deleted(b"z"));
        let (ranges, keys): (Vec<KeyRange>, KeyWrites) = writes.into_parts(1);
        assert_eq!(ranges.len(), 1);
        assert_eq!(keys.len(), 1);
    }
}
