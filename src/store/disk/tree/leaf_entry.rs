use crate::IndexEntry;
use crate::disk::{BlockId, Encoding, Page, ValueRun};

/// The values of a key in a [LeafPage](crate::disk::LeafPage), from its newest commit back.
///
/// # Note
/// - The newest value is the key's value. The older ones are kept for snapshots.
/// - A delete is kept as a version without a value, while a snapshot can see the value before it.
/// - A large value has a run of blocks of its own in the file, once a checkpoint writes it.
/// - A version that is dropped retires the blocks of its run.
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

    /// The run of blocks of a large value, once a checkpoint wrote it.
    run: Option<ValueRun>,
}

/// Gives a new run for the large value of a key and version that no checkpoint wrote yet.
///
/// # Note
/// - It gets the key, the version, then the value.
pub(crate) type NewRun<'a> = dyn FnMut(&[u8], u64, &[u8]) -> ValueRun + 'a;

impl LeafEntry {
    //! Constants

    /// The bytes of an encoded entry besides its key and versions: their lengths.
    pub(crate) const OVERHEAD: usize = 16;

    /// The bytes of an encoded version besides its value: the version, and its tag.
    pub(crate) const VERSION_OVERHEAD: usize = 9;

    /// The bytes of an encoded value besides the value: its length.
    pub(crate) const VALUE_OVERHEAD: usize = 8;

    /// The longest value in a leaf. A longer one is large, and has a run of blocks of its own.
    pub(crate) const MAX_INLINE: usize = Page::MAX_LEN / 4;
}

impl Version {
    //! Constants

    /// The tag of a version with a value.
    const VALUE: u8 = 0;

    /// The tag of a delete.
    const DELETE: u8 = 1;

    /// The tag of a version with a large value.
    const LARGE: u8 = 2;
}

impl LeafEntry {
    //! Construction

    /// Creates the [LeafEntry] of the `key` with the `value`, from the commit with the `version`.
    pub(crate) fn new(key: Vec<u8>, version: u64, value: Vec<u8>) -> Self {
        let value: Version = Version {
            version,
            value: Some(value),
            run: None,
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
        let versions: usize = self.versions.iter().map(Version::encoded_len).sum();
        Self::OVERHEAD + self.key.len() + versions
    }

    /// Gets the runs of the large values that a checkpoint wrote.
    #[cfg(test)]
    pub(crate) fn runs(&self) -> impl Iterator<Item = ValueRun> {
        self.versions.iter().filter_map(|version| version.run)
    }
}

impl Version {
    //! Properties

    /// Gets the length of the encoded version.
    fn encoded_len(&self) -> usize {
        let value: usize = match self.value.as_ref().map(Vec::len) {
            None => 0,
            Some(len) if len > LeafEntry::MAX_INLINE => ValueRun::ENCODED_LEN,
            Some(len) => LeafEntry::VALUE_OVERHEAD + len,
        };
        LeafEntry::VERSION_OVERHEAD + value
    }

    /// Gets the blocks of the run of the value, if it has one.
    fn run_blocks(&self) -> Vec<BlockId> {
        self.run.as_ref().map(ValueRun::blocks).unwrap_or_default()
    }
}

impl LeafEntry {
    //! Change

    /// Writes the `value`, from the commit with the `version`. No value deletes the key.
    ///
    /// # Note
    /// - The versions that no read from the `horizon` on can see are dropped.
    /// - A value from the same commit is replaced.
    /// - The blocks of the runs of the dropped versions go to the `retired` blocks.
    ///
    /// # Panics
    /// - If the `version` is older than the newest one.
    pub(crate) fn write(
        &mut self,
        version: u64,
        value: Option<Vec<u8>>,
        horizon: u64,
        retired: &mut Vec<BlockId>,
    ) {
        let newest: Option<&Version> = self.versions.first();
        debug_assert!(newest.is_none_or(|newest| newest.version <= version));

        if newest.is_some_and(|newest| newest.version == version) {
            retired.extend(self.versions.remove(0).run_blocks());
        }
        let run: Option<ValueRun> = None;
        self.versions.insert(
            0,
            Version {
                version,
                value,
                run,
            },
        );
        self.prune(horizon, retired);
    }

    /// Drops the versions that no read from the `horizon` on can see. It gives whether it did.
    ///
    /// # Note
    /// - A read sees the newest version at or below its own.
    /// - The blocks of the runs of the dropped versions go to the `retired` blocks.
    pub(crate) fn prune(&mut self, horizon: u64, retired: &mut Vec<BlockId>) -> bool {
        let len: usize = self.versions.len();
        if let Some(seen) = self
            .versions
            .iter()
            .position(|found| found.version <= horizon)
        {
            let is_value: bool = self.versions[seen].value.is_some();
            let dropped = self.versions.drain(seen + usize::from(is_value)..);
            retired.extend(dropped.flat_map(|version| version.run_blocks()));
        }
        self.versions.len() != len
    }

    /// Gives the large value of the `version` the `run` that a checkpoint wrote it to.
    ///
    /// # Note
    /// - It gives whether the entry still has the version.
    pub(crate) fn save_run(&mut self, version: u64, run: ValueRun) -> bool {
        let found: Option<&mut Version> = self
            .versions
            .iter_mut()
            .find(|found| found.version == version && found.value.is_some());
        let Some(found) = found else {
            return false;
        };
        debug_assert!(found.run.is_none());

        found.run = Some(run);
        true
    }

    /// Gets each large value whose bytes are yet to be read, with its run.
    ///
    /// # Note
    /// - An entry that is decoded has the runs of its large values, but not their bytes.
    pub(crate) fn unread_values(&mut self) -> impl Iterator<Item = (ValueRun, &mut Vec<u8>)> {
        let versions = self.versions.iter_mut();
        versions.filter_map(|version| Some((version.run?, version.value.as_mut()?)))
    }
}

impl LeafEntry {
    //! Encoding

    /// Appends the encoded entry to the `buffer`.
    ///
    /// # Note
    /// - It's the key, the number of versions, then each version, newest first.
    /// - A large value without a run gets one from the `new_run`.
    pub(crate) fn encode(&self, buffer: &mut Vec<u8>, new_run: &mut NewRun<'_>) {
        Encoding::put_bytes(buffer, &self.key);
        Encoding::put_number(buffer, self.versions.len() as u64);
        for version in &self.versions {
            version.encode(&self.key, buffer, new_run);
        }
    }

    /// Takes an encoded entry from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole entry, or one with no versions.
    pub(crate) fn decode(bytes: &mut &[u8]) -> Option<Self> {
        let key: Vec<u8> = Encoding::take_bytes(bytes)?;
        let count: u64 = Encoding::take_number(bytes)?;
        let versions: Vec<Version> = (0..count)
            .map(|_| Version::decode(bytes))
            .collect::<Option<Vec<Version>>>()?;
        (!versions.is_empty()).then_some(Self { key, versions })
    }
}

impl Version {
    //! Encoding

    /// Appends the encoded version of the `key` to the `buffer`.
    ///
    /// # Note
    /// - It's the version, a tag, then the value or the run of a large value, if there is one.
    /// - A large value without a run gets one from the `new_run`.
    fn encode(&self, key: &[u8], buffer: &mut Vec<u8>, new_run: &mut NewRun<'_>) {
        Encoding::put_number(buffer, self.version);
        match &self.value {
            Some(value) if value.len() > LeafEntry::MAX_INLINE => {
                let run: ValueRun = self
                    .run
                    .unwrap_or_else(|| new_run(key, self.version, value));
                buffer.push(Self::LARGE);
                run.encode(buffer);
            }
            Some(value) => {
                buffer.push(Self::VALUE);
                Encoding::put_bytes(buffer, value);
            }
            None => buffer.push(Self::DELETE),
        }
    }

    /// Takes an encoded version from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole version.
    /// - A large value has its run, but its bytes are yet to be read.
    fn decode(bytes: &mut &[u8]) -> Option<Self> {
        let version: u64 = Encoding::take_number(bytes)?;
        let (value, run): (Option<Vec<u8>>, Option<ValueRun>) = match Encoding::take_tag(bytes)? {
            Self::VALUE => (Some(Encoding::take_bytes(bytes)?), None),
            Self::DELETE => (None, None),
            Self::LARGE => (Some(Vec::default()), Some(Self::take_run(bytes)?)),
            _ => return None,
        };
        Some(Self {
            version,
            value,
            run,
        })
    }

    /// Takes the run of a large value from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole run of a value that is large.
    fn take_run(bytes: &mut &[u8]) -> Option<ValueRun> {
        let run: ValueRun = ValueRun::decode(bytes)?;
        (run.len() > LeafEntry::MAX_INLINE as u64).then_some(run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives a run for a large value, which the test has none of.
    fn no_run(_: &[u8], _: u64, _: &[u8]) -> ValueRun {
        panic!("a large value");
    }

    /// A value as the version that wrote it and its bytes.
    type Found<'a> = (u64, &'a [u8]);

    /// Makes an entry of the key `k` with a version of each of the `values`, oldest first.
    fn entry(values: &[(u64, Option<&[u8]>)]) -> LeafEntry {
        let mut entry: LeafEntry = LeafEntry::new(b"k".to_vec(), 0, b"0".to_vec());
        for (version, value) in values {
            entry.write(*version, value.map(<[u8]>::to_vec), 0, &mut Vec::default());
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
            let is_pruned: bool = entry.prune(*horizon, &mut Vec::default());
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
        entry.write(2, Some(b"two".to_vec()), 0, &mut Vec::default());
        entry.write(3, None, 1, &mut Vec::default());
        assert_eq!(
            versions(&entry),
            [
                (3, None),
                (2, Some(b"two".as_slice())),
                (0, Some(b"0".as_slice()))
            ]
        );
        entry.write(3, Some(b"3".to_vec()), 1, &mut Vec::default());
        assert_eq!(entry.len(), 3);
        entry.write(4, None, 4, &mut Vec::default());
        assert!(entry.is_empty());
    }

    #[test]
    fn encoded_len() {
        let entry: LeafEntry = entry(&[(2, Some(b"22")), (4, None)]);
        let values: usize = 3 * LeafEntry::VERSION_OVERHEAD + 2 * LeafEntry::VALUE_OVERHEAD + 1 + 2;
        assert_eq!(entry.encoded_len(), LeafEntry::OVERHEAD + 1 + values);
        let mut buffer: Vec<u8> = Vec::default();
        entry.encode(&mut buffer, &mut no_run);
        assert_eq!(buffer.len(), entry.encoded_len());
    }

    #[test]
    fn encode_then_decode() {
        let entry: LeafEntry = entry(&[(2, Some(b"22")), (4, None), (6, Some(b""))]);
        let mut buffer: Vec<u8> = Vec::default();
        entry.encode(&mut buffer, &mut no_run);
        buffer.push(9);
        let mut rest: &[u8] = &buffer;
        assert_eq!(LeafEntry::decode(&mut rest), Some(entry));
        assert_eq!(rest, [9]);
        for len in 0..buffer.len() - 1 {
            assert_eq!(LeafEntry::decode(&mut &buffer[..len]), None, "len: {len}");
        }
    }

    #[test]
    fn encode_a_large_value() {
        let large: Vec<u8> = vec![5; LeafEntry::MAX_INLINE + 1];
        let mut entry: LeafEntry = LeafEntry::new(b"k".to_vec(), 1, large.clone());
        entry.write(2, Some(b"2".to_vec()), 0, &mut Vec::default());
        let run: ValueRun = ValueRun::new(BlockId::new(9), &large);
        let mut runs: Vec<(Vec<u8>, u64)> = Vec::default();
        let mut buffer: Vec<u8> = Vec::default();
        entry.encode(&mut buffer, &mut |key, version, value| {
            runs.push((key.to_vec(), version));
            ValueRun::new(BlockId::new(9), value)
        });
        assert_eq!(runs, [(b"k".to_vec(), 1)]);
        assert_eq!(buffer.len(), entry.encoded_len());
        let mut decoded: LeafEntry = LeafEntry::decode(&mut &buffer[..]).unwrap();
        for (found, value) in decoded.unread_values() {
            assert_eq!(found, run);
            *value = large.clone();
        }
        assert!(entry.save_run(1, run));
        assert_eq!(decoded, entry);
        let mut again: Vec<u8> = Vec::default();
        entry.encode(&mut again, &mut no_run);
        assert_eq!(again, buffer);
    }

    #[test]
    fn dropped_versions_retire_their_runs() {
        let large: Vec<u8> = vec![5; LeafEntry::MAX_INLINE + 1];
        let run: ValueRun = ValueRun::new(BlockId::new(9), &large);
        let mut entry: LeafEntry = LeafEntry::new(b"k".to_vec(), 1, large.clone());
        assert!(entry.save_run(1, run));
        assert!(!entry.save_run(2, run));
        let mut retired: Vec<BlockId> = Vec::default();
        entry.write(2, None, 1, &mut retired);
        assert_eq!((entry.runs().count(), retired.len()), (1, 0));
        assert!(entry.prune(2, &mut retired));
        assert!(entry.is_empty());
        assert_eq!(retired, run.blocks());
        let mut replaced: LeafEntry = LeafEntry::new(b"k".to_vec(), 1, large);
        assert!(replaced.save_run(1, run));
        let mut retired: Vec<BlockId> = Vec::default();
        replaced.write(1, Some(b"1".to_vec()), 0, &mut retired);
        assert_eq!(retired, run.blocks());
    }

    #[test]
    fn decode_a_broken_entry() {
        let mut no_versions: Vec<u8> = Vec::default();
        Encoding::put_bytes(&mut no_versions, b"k");
        Encoding::put_number(&mut no_versions, 0);
        let mut bad_tag: Vec<u8> = no_versions.clone();
        bad_tag[9] = 1;
        Encoding::put_number(&mut bad_tag, 1);
        bad_tag.push(7);
        let test_cases: &[(&str, &[u8])] = &[("no versions", &no_versions), ("bad tag", &bad_tag)];
        for (name, bytes) in test_cases {
            assert_eq!(LeafEntry::decode(&mut &bytes[..]), None, "case: {name}");
        }
    }
}
