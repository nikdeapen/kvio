use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

/// What an [IndexTransaction](crate::IndexTransaction) read from the store.
///
/// # Note
/// - It has the keys that were read and the ranges that scans covered, not what they held.
/// - A range goes from its first key up to the key it ends before. Ranges that meet are joined.
#[derive(Debug, Default)]
pub(super) struct Reads {
    keys: BTreeSet<Vec<u8>>,

    /// The first key of each range, with the key it ends before. Without one, it has no end.
    ranges: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl Reads {
    //! Add

    /// Adds the read of the `key`.
    pub(super) fn add_key(&mut self, key: &[u8]) {
        if !self.keys.contains(key) {
            self.keys.insert(key.to_vec());
        }
    }

    /// Adds the read of the range between the `start` and the `end`.
    pub(super) fn add_range(&mut self, start: Bound<&[u8]>, end: Bound<&[u8]>) {
        let first: Vec<u8> = match start {
            Bound::Unbounded => Vec::default(),
            Bound::Included(start) => start.to_vec(),
            Bound::Excluded(start) => Self::key_after(start),
        };
        let end: Option<Vec<u8>> = match end {
            Bound::Unbounded => None,
            Bound::Included(end) => Some(Self::key_after(end)),
            Bound::Excluded(end) => Some(end.to_vec()),
        };
        if end.as_ref().is_none_or(|end| first < *end) {
            self.add_from(first, end);
        }
    }

    /// Gets the key right after the `key` in key order.
    fn key_after(key: &[u8]) -> Vec<u8> {
        [key, &[0]].concat()
    }

    /// Adds the range from the `first` key up to the `end` key, joined with the ranges it meets.
    ///
    /// # Note
    /// - No two ranges meet, so the ranges that start in the joined range end it at the latest.
    fn add_from(&mut self, first: Vec<u8>, mut end: Option<Vec<u8>>) {
        let up_to = (Bound::Unbounded, Bound::Included(first.as_slice()));
        let first: Vec<u8> = match self.ranges.range::<[u8], _>(up_to).last() {
            Some((start, reach)) if reach.as_ref().is_none_or(|reach| first <= *reach) => {
                start.clone()
            }
            _ => first,
        };
        let last: Bound<&[u8]> = end.as_deref().map_or(Bound::Unbounded, Bound::Included);
        let within = (Bound::Included(first.as_slice()), last);
        let joined = self.ranges.range::<[u8], _>(within);
        let joined: Vec<Vec<u8>> = joined.map(|(start, _)| start.clone()).collect();
        for start in joined {
            if let Some(reach) = self.ranges.remove(&start) {
                end = end.zip(reach).map(|(end, reach)| end.max(reach));
            }
        }
        self.ranges.insert(first, end);
    }
}

impl Reads {
    //! Properties

    /// Checks whether the `key` was read, by itself or in a range.
    pub(super) fn has(&self, key: &[u8]) -> bool {
        let is_in_range = || {
            let up_to = (Bound::Unbounded, Bound::Included(key));
            let before: Option<(&Vec<u8>, &Option<Vec<u8>>)> =
                self.ranges.range::<[u8], _>(up_to).last();
            before.is_some_and(|(_, end)| end.as_deref().is_none_or(|end| key < end))
        };
        self.keys.contains(key) || is_in_range()
    }

    /// Checks whether one of the `keys` was read.
    ///
    /// # Note
    /// - The `keys` are in key order.
    /// - It looks up whichever are fewer: the keys in the reads, or the reads in the keys.
    pub(super) fn has_any(&self, keys: &[Vec<u8>]) -> bool {
        debug_assert!(keys.is_sorted());

        if keys.len() <= self.keys.len() + self.ranges.len() {
            return keys.iter().any(|key| self.has(key));
        }
        let is_key = || self.keys.iter().any(|key| keys.binary_search(key).is_ok());
        let is_in_range = |(first, end): (&Vec<u8>, &Option<Vec<u8>>)| {
            let index: usize = keys.partition_point(|key| key < first);
            keys.get(index)
                .is_some_and(|key| end.as_ref().is_none_or(|end| key < end))
        };
        is_key() || self.ranges.iter().any(is_in_range)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds of a range.
    type Range<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

    /// The first key of a range, with the key it ends before.
    type Kept<'a> = (&'a [u8], Option<&'a [u8]>);

    /// Makes the reads of the `ranges`, added in order.
    fn reads_of(ranges: &[Range]) -> Reads {
        let mut reads: Reads = Reads::default();
        for (start, end) in ranges {
            reads.add_range(*start, *end);
        }
        reads
    }

    #[test]
    fn add_range() {
        let (included, excluded) = (Bound::Included, Bound::Excluded);
        let all: Bound<&[u8]> = Bound::Unbounded;
        let test_cases: &[(&[Range], &[Kept])] = &[
            (&[(included(b"b"), excluded(b"d"))], &[(b"b", Some(b"d"))]),
            (
                &[(excluded(b"b"), included(b"d"))],
                &[(b"b\0", Some(b"d\0"))],
            ),
            (&[(all, excluded(b"d"))], &[(b"", Some(b"d"))]),
            (&[(included(b"b"), all)], &[(b"b", None)]),
            (&[(included(b"b"), excluded(b"b"))], &[]),
            (&[(excluded(b"b"), included(b"b"))], &[]),
            (&[(included(b"d"), included(b"b"))], &[]),
            (
                &[
                    (included(b"b"), excluded(b"d")),
                    (included(b"f"), excluded(b"h")),
                ],
                &[(b"b", Some(b"d")), (b"f", Some(b"h"))],
            ),
            (
                &[
                    (included(b"b"), excluded(b"d")),
                    (included(b"d"), excluded(b"f")),
                ],
                &[(b"b", Some(b"f"))],
            ),
            (
                &[
                    (included(b"d"), excluded(b"f")),
                    (included(b"b"), included(b"d")),
                ],
                &[(b"b", Some(b"f"))],
            ),
            (
                &[
                    (included(b"b"), included(b"c")),
                    (excluded(b"c"), included(b"e")),
                ],
                &[(b"b", Some(b"e\0"))],
            ),
            (
                &[
                    (included(b"b"), excluded(b"h")),
                    (included(b"d"), excluded(b"f")),
                ],
                &[(b"b", Some(b"h"))],
            ),
            (
                &[
                    (included(b"b"), excluded(b"c")),
                    (included(b"e"), excluded(b"f")),
                    (included(b"h"), all),
                    (included(b"a"), excluded(b"i")),
                ],
                &[(b"a", None)],
            ),
            (
                &[
                    (included(b"b"), excluded(b"c")),
                    (included(b"e"), excluded(b"g")),
                    (included(b"i"), excluded(b"k")),
                    (included(b"c\0"), excluded(b"f")),
                ],
                &[(b"b", Some(b"c")), (b"c\0", Some(b"g")), (b"i", Some(b"k"))],
            ),
        ];
        for (ranges, expected) in test_cases {
            let reads: Reads = reads_of(ranges);
            let kept: Vec<Kept> = reads
                .ranges
                .iter()
                .map(|(first, end)| (first.as_slice(), end.as_deref()))
                .collect();
            assert_eq!(kept, *expected, "ranges: {ranges:?}");
        }
    }

    #[test]
    fn has() {
        let (included, excluded) = (Bound::Included, Bound::Excluded);
        let mut reads: Reads = reads_of(&[
            (included(b"b"), excluded(b"d")),
            (excluded(b"f"), included(b"h")),
            (included(b"x"), Bound::Unbounded),
        ]);
        reads.add_key(b"e");
        reads.add_key(b"e");
        let test_cases: &[(&[u8], bool)] = &[
            (b"", false),
            (b"a", false),
            (b"b", true),
            (b"c", true),
            (b"d", false),
            (b"e", true),
            (b"e\0", false),
            (b"f", false),
            (b"f\0", true),
            (b"h", true),
            (b"h\0", false),
            (b"w", false),
            (b"x", true),
            (b"zzz", true),
        ];
        for (key, expected) in test_cases {
            assert_eq!(reads.has(key), *expected, "key: {key:?}");
        }
        assert!(reads_of(&[(Bound::Unbounded, Bound::Unbounded)]).has(b""));
    }

    #[test]
    fn has_any() {
        let (included, excluded) = (Bound::Included, Bound::Excluded);
        let mut reads: Reads = reads_of(&[(included(b"d"), excluded(b"f"))]);
        reads.add_key(b"h");
        let test_cases: &[(&[&[u8]], bool)] = &[
            (&[], false),
            (&[b"a"], false),
            (&[b"d"], true),
            (&[b"h"], true),
            (&[b"a", b"b", b"c"], false),
            (&[b"a", b"b", b"e"], true),
            (&[b"a", b"f", b"g", b"i"], false),
            (&[b"a", b"f", b"h", b"i"], true),
            (&[b"a", b"c", b"e\0", b"z"], true),
            (&[b"f", b"g", b"h\0", b"z"], false),
        ];
        for (keys, expected) in test_cases {
            let keys: Vec<Vec<u8>> = keys.iter().map(|key| key.to_vec()).collect();
            assert_eq!(reads.has_any(&keys), *expected, "keys: {keys:?}");
        }
        let after: Reads = reads_of(&[(included(b"x"), Bound::Unbounded)]);
        let keys: Vec<Vec<u8>> = vec![b"a".to_vec(), b"y".to_vec()];
        assert!(after.has_any(&keys));
        assert!(!after.has_any(&keys[..1]));
    }
}
