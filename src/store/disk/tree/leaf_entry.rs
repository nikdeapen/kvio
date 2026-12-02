use crate::IndexEntry;

/// The values of a key in a [LeafPage](crate::disk::LeafPage), from its newest commit back.
///
/// # Note
/// - The newest value is the key's value. The older ones are kept for snapshots.
/// - A delete is kept as a version without a value, while a snapshot can see the value before it.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct LeafEntry {
    pub(crate) key: Vec<u8>,
    versions: Vec<Version>,
}

/// A value of a key, from the commit with the version. No value is a delete.
#[derive(Clone, Eq, PartialEq, Debug)]
struct Version {
    version: u64,
    value: Option<Vec<u8>>,
}

impl LeafEntry {
    //! Constants

    /// The bytes of an encoded entry besides its key and versions: their lengths.
    pub(crate) const OVERHEAD: usize = 8;

    /// The bytes of an encoded version besides its value: the version, and the value's length.
    pub(crate) const VERSION_OVERHEAD: usize = 12;
}

impl LeafEntry {
    //! Construction

    /// Creates the [LeafEntry] of the `key` with the `value`, from the commit with the `version`.
    pub(crate) fn new(key: Vec<u8>, version: u64, value: Vec<u8>) -> Self {
        let value: Version = Version {
            version,
            value: Some(value),
        };
        Self {
            key,
            versions: vec![value],
        }
    }
}

impl LeafEntry {
    //! Properties

    /// Gets the value of the key as of the `version`, unless it had none then.
    pub(crate) fn at(&self, version: u64) -> Option<IndexEntry<'_>> {
        let found: &Version = self
            .versions
            .iter()
            .find(|found| found.version <= version)?;
        let value: &[u8] = found.value.as_deref()?;
        Some(IndexEntry {
            version: found.version,
            value,
        })
    }

    /// Gets the number of versions.
    pub(crate) fn len(&self) -> usize {
        self.versions.len()
    }

    /// Checks whether the entry has no versions left.
    pub(crate) fn is_empty(&self) -> bool {
        self.versions.is_empty()
    }

    /// Gets the length of the encoded entry.
    pub(crate) fn encoded_len(&self) -> usize {
        let values = self.versions.iter().map(|version| {
            let value: usize = version.value.as_ref().map_or(0, Vec::len);
            Self::VERSION_OVERHEAD + value
        });
        Self::OVERHEAD + self.key.len() + values.sum::<usize>()
    }
}

impl LeafEntry {
    //! Change

    /// Writes the `value`, from the commit with the `version`. No value deletes the key.
    ///
    /// # Note
    /// - The versions that no read from the `horizon` on can see are dropped.
    /// - A value from the same commit is replaced.
    ///
    /// # Panics
    /// - If the `version` is older than the newest one.
    pub(crate) fn write(&mut self, version: u64, value: Option<Vec<u8>>, horizon: u64) {
        let newest: Option<&Version> = self.versions.first();
        debug_assert!(newest.is_none_or(|newest| newest.version <= version));

        if newest.is_some_and(|newest| newest.version == version) {
            self.versions.remove(0);
        }
        self.versions.insert(0, Version { version, value });
        self.prune(horizon);
    }

    /// Drops the versions that no read from the `horizon` on can see. It gives whether it did.
    ///
    /// # Note
    /// - A read sees the newest version at or below its own.
    pub(crate) fn prune(&mut self, horizon: u64) -> bool {
        let len: usize = self.versions.len();
        if let Some(seen) = self
            .versions
            .iter()
            .position(|found| found.version <= horizon)
        {
            let is_value: bool = self.versions[seen].value.is_some();
            self.versions.truncate(seen + usize::from(is_value));
        }
        self.versions.len() != len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value as the version that wrote it and its bytes.
    type Found<'a> = (u64, &'a [u8]);

    /// Makes an entry of the key `k` with a version of each of the `values`, oldest first.
    fn entry(values: &[(u64, Option<&[u8]>)]) -> LeafEntry {
        let mut entry: LeafEntry = LeafEntry::new(b"k".to_vec(), 0, b"0".to_vec());
        for (version, value) in values {
            entry.write(*version, value.map(<[u8]>::to_vec), 0);
        }
        entry
    }

    /// Gets the versions of the `entry` with their values, newest first.
    fn versions(entry: &LeafEntry) -> Vec<(u64, Option<&[u8]>)> {
        let versions = entry.versions.iter();
        versions
            .map(|version| (version.version, version.value.as_deref()))
            .collect()
    }

    #[test]
    fn at() {
        let entry: LeafEntry = entry(&[(2, Some(b"2")), (4, None), (6, Some(b"6"))]);
        let test_cases: &[(u64, Option<Found>)] = &[
            (0, Some((0, b"0"))),
            (1, Some((0, b"0"))),
            (2, Some((2, b"2"))),
            (3, Some((2, b"2"))),
            (4, None),
            (5, None),
            (6, Some((6, b"6"))),
            (9, Some((6, b"6"))),
        ];
        for (version, expected) in test_cases {
            let found: Option<Found> = entry.at(*version).map(|at| (at.version, at.value));
            assert_eq!(found, *expected, "version: {version}");
        }
    }

    #[test]
    fn prune() {
        let values: &[(u64, Option<&[u8]>)] = &[(2, Some(b"2")), (4, None), (6, Some(b"6"))];
        let test_cases: &[(u64, &[u64])] = &[
            (0, &[6, 4, 2, 0]),
            (1, &[6, 4, 2, 0]),
            (2, &[6, 4, 2]),
            (3, &[6, 4, 2]),
            (4, &[6]),
            (5, &[6]),
            (6, &[6]),
            (9, &[6]),
        ];
        for (horizon, expected) in test_cases {
            let mut entry: LeafEntry = entry(values);
            let is_pruned: bool = entry.prune(*horizon);
            let kept: Vec<u64> = versions(&entry)
                .iter()
                .map(|(version, _)| *version)
                .collect();
            assert_eq!(kept, *expected, "horizon: {horizon}");
            assert_eq!(is_pruned, expected.len() < 4, "horizon: {horizon}");
        }
    }

    #[test]
    fn write() {
        let mut entry: LeafEntry = entry(&[(2, Some(b"2"))]);
        entry.write(2, Some(b"two".to_vec()), 0);
        entry.write(3, None, 1);
        assert_eq!(
            versions(&entry),
            [
                (3, None),
                (2, Some(b"two".as_slice())),
                (0, Some(b"0".as_slice()))
            ]
        );
        entry.write(3, Some(b"3".to_vec()), 1);
        assert_eq!(entry.len(), 3);
        entry.write(4, None, 4);
        assert!(entry.is_empty());
    }

    #[test]
    fn encoded_len() {
        let entry: LeafEntry = entry(&[(2, Some(b"22")), (4, None)]);
        let values: usize = 3 * LeafEntry::VERSION_OVERHEAD + 1 + 2;
        assert_eq!(entry.encoded_len(), LeafEntry::OVERHEAD + 1 + values);
    }
}
