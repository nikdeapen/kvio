use crate::disk::{BlockId, Encoding, Page, ValueRun};
use crate::{IndexEntry, IndexValue};

/// The values of a key in a [LeafPage](crate::disk::LeafPage), from its newest commit back.
///
/// # Note
/// - The newest value is the key's value. The older ones are kept for snapshots.
/// - A delete is kept as a version without a value, while a snapshot can see the value before it.
/// - A large value has a run of blocks of its own in the file, once a checkpoint writes it.
/// - Then its bytes leave memory. A read reads them from the run.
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
    value: Option<Value>,
}

/// The value of a [Version].
#[derive(Clone, Eq, PartialEq, Debug)]
enum Value {
    /// The bytes. A large value has them until a checkpoint writes it.
    Bytes(Vec<u8>),

    /// The run that a checkpoint wrote a large value to.
    Stored(ValueRun),
}

/// A version of a key, with its value. No value is a delete.
pub(crate) type VersionOf<'a> = (u64, Option<IndexValue<'a, ValueRun>>);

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

    /// The fewest bytes an encoded entry can occupy.
    pub(crate) const MIN_ENCODED_LEN: usize = Self::OVERHEAD + Self::VERSION_OVERHEAD;
}

impl Version {
    //! Constants

    /// The tag of a version with a value.
    const VALUE: u8 = 0;

    /// The tag of a delete.
    const DELETE: u8 = 1;

    /// The tag of a version with a large value.
    const LARGE: u8 = 2;

    /// The tag of a version with a large value that is compressed in its run.
    const COMPRESSED: u8 = 3;
}

impl LeafEntry {
    //! Construction

    /// Creates the [LeafEntry] of the `key` with the `value`, from the commit with the `version`.
    pub(crate) fn new(key: Vec<u8>, version: u64, value: Vec<u8>) -> Self {
        let value: Version = Version {
            version,
            value: Some(Value::Bytes(value)),
        };
        Self {
            key,
            versions: vec![value],
        }
    }
}

impl LeafEntry {
    //! Properties

    /// Gets the version at the `index`, from the newest back.
    pub(crate) fn version_at(&self, index: usize) -> Option<VersionOf<'_>> {
        let found: &Version = self.versions.get(index)?;
        let value = found.value.as_ref().map(|value| match value {
            Value::Bytes(bytes) => IndexValue::Bytes(bytes.as_slice()),
            Value::Stored(run) => IndexValue::Stored(*run),
        });
        Some((found.version, value))
    }

    /// Gets the value of the key as of the `version`, unless it had none then.
    pub(crate) fn at(&self, version: u64) -> Option<IndexEntry<'_, ValueRun>> {
        let found: &Version = self
            .versions
            .iter()
            .find(|found| found.version <= version)?;
        let value: IndexValue<ValueRun> = match found.value.as_ref()? {
            Value::Bytes(bytes) => IndexValue::Bytes(bytes),
            Value::Stored(run) => IndexValue::Stored(*run),
        };
        Some(IndexEntry {
            version: found.version,
            value,
        })
    }

    /// Gets the number of versions.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.versions.len()
    }

    /// Gets the lowest horizon at which pruning drops a version, if any version can be dropped.
    pub(crate) fn stale_version(&self) -> Option<u64> {
        if self.versions.len() > 1 {
            Some(self.versions[self.versions.len() - 2].version)
        } else if self
            .versions
            .first()
            .is_some_and(|version| version.value.is_none())
        {
            Some(0)
        } else {
            None
        }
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

    /// Gets the number of bytes of the large values in memory, which no checkpoint wrote yet.
    pub(crate) fn large_len(&self) -> usize {
        let values = self
            .versions
            .iter()
            .filter_map(|version| match &version.value {
                Some(Value::Bytes(bytes)) if bytes.len() > Self::MAX_INLINE => Some(bytes.len()),
                _ => None,
            });
        values.sum()
    }

    /// Gets the runs of the large values that a checkpoint wrote.
    #[cfg(test)]
    pub(crate) fn runs(&self) -> impl Iterator<Item = ValueRun> {
        self.versions.iter().filter_map(Version::run)
    }

    /// Gets the number of bytes of the values in memory.
    #[cfg(test)]
    pub(crate) fn bytes_len(&self) -> usize {
        let values = self
            .versions
            .iter()
            .filter_map(|version| version.value.as_ref());
        values
            .map(|value| match value {
                Value::Bytes(bytes) => bytes.len(),
                Value::Stored(_) => 0,
            })
            .sum()
    }
}

impl Version {
    //! Properties

    /// Gets the length of the encoded version.
    fn encoded_len(&self) -> usize {
        let value: usize = match &self.value {
            None => 0,
            Some(Value::Bytes(bytes)) if bytes.len() > LeafEntry::MAX_INLINE => {
                ValueRun::ENCODED_LEN
            }
            Some(Value::Bytes(bytes)) => LeafEntry::VALUE_OVERHEAD + bytes.len(),
            Some(Value::Stored(_)) => ValueRun::ENCODED_LEN,
        };
        LeafEntry::VERSION_OVERHEAD + value
    }

    /// Gets the run that a checkpoint wrote the value to, if it has one.
    fn run(&self) -> Option<ValueRun> {
        match self.value {
            Some(Value::Stored(run)) => Some(run),
            _ => None,
        }
    }

    /// Gets the blocks of the run of the value, if it has one.
    fn run_blocks(&self) -> Vec<BlockId> {
        self.run()
            .as_ref()
            .map(ValueRun::blocks)
            .unwrap_or_default()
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
        let value: Option<Value> = value.map(Value::Bytes);
        self.versions.insert(0, Version { version, value });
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
        while self
            .versions
            .last()
            .is_some_and(|version| version.value.is_none())
        {
            self.versions.pop();
        }
        self.versions.len() != len
    }

    /// Gives the large value of the `version` the `run` that a checkpoint wrote it to.
    ///
    /// # Note
    /// - Its bytes leave memory, since a read reads them from the run.
    /// - It gives whether the entry still has the version.
    ///
    /// # Panics
    /// - If the value of the version isn't the one of the run.
    pub(crate) fn save_run(&mut self, version: u64, run: ValueRun) -> bool {
        let found: Option<&mut Version> = self
            .versions
            .iter_mut()
            .find(|found| found.version == version && found.value.is_some());
        let Some(found) = found else {
            return false;
        };
        debug_assert!(matches!(&found.value, Some(Value::Bytes(bytes)) if run.is_of(bytes)));

        found.value = Some(Value::Stored(run));
        true
    }

    /// Replaces a stored `old` run at `version` with `new`, returning whether it was found.
    pub(crate) fn replace_run(&mut self, version: u64, old: ValueRun, new: ValueRun) -> bool {
        for entry in &mut self.versions {
            if entry.version == version
                && matches!(entry.value, Some(Value::Stored(run)) if run == old)
            {
                entry.value = Some(Value::Stored(new));
                return true;
            }
        }
        false
    }
}

impl LeafEntry {
    //! Encoding

    /// Appends the encoded entry to the `buffer`.
    ///
    /// # Note
    /// - It's the key, the number of versions, then each version, newest first.
    /// - The key is without its first `prefix` bytes, which its page stores once.
    /// - A large value without a run gets one from the `new_run`.
    ///
    /// # Panics
    /// - If the key is shorter than the `prefix`.
    pub(crate) fn encode(&self, prefix: usize, buffer: &mut Vec<u8>, new_run: &mut NewRun<'_>) {
        Encoding::put_bytes(buffer, &self.key[prefix..]);
        Encoding::put_number(buffer, self.versions.len() as u64);
        for version in &self.versions {
            version.encode(&self.key, buffer, new_run);
        }
    }

    /// Takes an encoded entry whose key starts with the `prefix` from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole entry, or one with no versions.
    #[cfg(test)]
    pub(crate) fn decode(bytes: &mut &[u8], prefix: &[u8]) -> Option<Self> {
        let (key, body): (&[u8], &[u8]) = Self::take_parts(bytes)?;
        Some(Self::from_parts([prefix, key].concat(), body))
    }

    /// Creates the entry of the `key` with the versions of the `body`. See [LeafEntry::take_parts].
    pub(crate) fn from_parts(key: Vec<u8>, body: &[u8]) -> Self {
        Self::from_versions(key, Self::versions_of(body))
    }

    /// Takes an encoded entry from the front of the `bytes`, without a copy.
    ///
    /// # Note
    /// - It gives the key as it is encoded, then the body, which is the number of versions and the versions.
    /// - It gives `None` if the bytes don't start with a whole entry, or one with no versions.
    pub(crate) fn take_parts<'a>(bytes: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
        let key: &[u8] = Encoding::take_slice(bytes)?;
        let body: &[u8] = bytes;
        let count: u64 = Encoding::take_number(bytes)?;
        if count == 0 || count > (bytes.len() / Self::VERSION_OVERHEAD) as u64 {
            return None;
        }
        let mut newer: u64 = u64::MAX;
        for index in 0..count {
            let (version, _): VersionOf = Self::take_version(bytes)?;
            if index > 0 && version >= newer {
                return None;
            }
            newer = version;
        }
        let body_len: usize = body.len() - bytes.len();
        Some((key, &body[..body_len]))
    }

    /// Gets the versions of the `body` of an entry from [LeafEntry::take_parts], newest first.
    pub(crate) fn versions_of(body: &[u8]) -> impl Iterator<Item = VersionOf<'_>> {
        let mut rest: &[u8] = body.get(8..).unwrap_or_default();
        std::iter::from_fn(move || Self::take_version(&mut rest))
    }

    /// Creates the entry of the `key` with the `versions`, newest first.
    fn from_versions<'a>(key: Vec<u8>, versions: impl Iterator<Item = VersionOf<'a>>) -> Self {
        let versions = versions.map(|(version, value)| Version {
            version,
            value: value.map(|value| match value {
                IndexValue::Bytes(bytes) => Value::Bytes(bytes.to_vec()),
                IndexValue::Stored(run) => Value::Stored(run),
            }),
        });
        Self {
            key,
            versions: versions.collect(),
        }
    }

    /// Takes an encoded version from the front of the `bytes`, without a copy.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole version.
    /// - A large value has its run. Its bytes stay in the file.
    pub(crate) fn take_version<'a>(bytes: &mut &'a [u8]) -> Option<VersionOf<'a>> {
        let version: u64 = Encoding::take_number(bytes)?;
        let value: Option<IndexValue<ValueRun>> = match Encoding::take_tag(bytes)? {
            Version::VALUE => {
                let value: &[u8] = Encoding::take_slice(bytes)?;
                (value.len() <= Self::MAX_INLINE).then_some(Some(IndexValue::Bytes(value)))?
            }
            Version::DELETE => None,
            Version::LARGE => Some(IndexValue::Stored(Version::take_run(bytes)?)),
            Version::COMPRESSED => Some(IndexValue::Stored(Version::take_compressed_run(bytes)?)),
            _ => return None,
        };
        Some((version, value))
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
            Some(Value::Bytes(bytes)) if bytes.len() > LeafEntry::MAX_INLINE => {
                Self::encode_run(new_run(key, self.version, bytes), buffer);
            }
            Some(Value::Bytes(bytes)) => {
                buffer.push(Self::VALUE);
                Encoding::put_bytes(buffer, bytes);
            }
            Some(Value::Stored(run)) => Self::encode_run(*run, buffer),
            None => buffer.push(Self::DELETE),
        }
    }

    /// Appends the tag of the `run`, then the run, to the `buffer`.
    fn encode_run(run: ValueRun, buffer: &mut Vec<u8>) {
        buffer.push(match run.is_compressed() {
            true => Self::COMPRESSED,
            false => Self::LARGE,
        });
        run.encode(buffer);
    }

    /// Takes the run of a large value from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole run of a value that is large.
    fn take_run(bytes: &mut &[u8]) -> Option<ValueRun> {
        let run: ValueRun = ValueRun::decode(bytes)?;
        (run.len() > LeafEntry::MAX_INLINE as u64).then_some(run)
    }

    /// Takes the run of a large value that is compressed in it from the front of the `bytes`.
    ///
    /// # Note
    /// - It gives `None` if the bytes don't start with a whole run, with more than a length.
    fn take_compressed_run(bytes: &mut &[u8]) -> Option<ValueRun> {
        let run: ValueRun = ValueRun::decode(bytes)?;
        (run.len() > 4).then_some(run.to_compressed())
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

    /// Gets the bytes of the `value`, which is in memory.
    fn bytes(value: &Value) -> &[u8] {
        match value {
            Value::Bytes(bytes) => bytes,
            Value::Stored(run) => panic!("a stored value: {run:?}"),
        }
    }

    /// Gets the versions of the `entry` with their values, newest first.
    fn versions(entry: &LeafEntry) -> Vec<(u64, Option<&[u8]>)> {
        let versions = entry.versions.iter();
        versions
            .map(|version| (version.version, version.value.as_ref().map(bytes)))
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
            let found: Option<Found> = entry.at(*version).map(|at| match at.value {
                IndexValue::Bytes(bytes) => (at.version, bytes),
                IndexValue::Stored(run) => panic!("a stored value: {run:?}"),
            });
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
        entry.encode(0, &mut buffer, &mut no_run);
        assert_eq!(buffer.len(), entry.encoded_len());
    }

    #[test]
    fn encode_then_decode() {
        let entry: LeafEntry = entry(&[(2, Some(b"22")), (4, None), (6, Some(b""))]);
        let mut buffer: Vec<u8> = Vec::default();
        entry.encode(0, &mut buffer, &mut no_run);
        buffer.push(9);
        let mut rest: &[u8] = &buffer;
        assert_eq!(LeafEntry::decode(&mut rest, &[]), Some(entry));
        assert_eq!(rest, [9]);
        for len in 0..buffer.len() - 1 {
            assert_eq!(
                LeafEntry::decode(&mut &buffer[..len], &[]),
                None,
                "len: {len}"
            );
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
        entry.encode(0, &mut buffer, &mut |key, version, value| {
            runs.push((key.to_vec(), version));
            ValueRun::new(BlockId::new(9), value)
        });
        assert_eq!(runs, [(b"k".to_vec(), 1)]);
        assert_eq!(buffer.len(), entry.encoded_len());
        let decoded: LeafEntry = LeafEntry::decode(&mut &buffer[..], &[]).unwrap();
        assert_eq!(entry.bytes_len(), large.len() + 1);
        assert!(entry.save_run(1, run));
        assert_eq!(entry.bytes_len(), 1);
        assert_eq!(decoded, entry);
        let found: Option<IndexValue<ValueRun>> = entry.at(1).map(|at| at.value);
        assert_eq!(found, Some(IndexValue::Stored(run)));
        assert_eq!(entry.encoded_len(), buffer.len());
        let mut again: Vec<u8> = Vec::default();
        entry.encode(0, &mut again, &mut no_run);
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
    fn prune_drops_trailing_deletes() {
        let mut deleted: LeafEntry = entry(&[(2, None), (3, None)]);
        assert!(deleted.prune(2, &mut Vec::default()));
        assert!(deleted.is_empty());
        let mut replaced: LeafEntry = entry(&[(2, None), (3, None), (4, Some(b"4"))]);
        assert!(replaced.prune(2, &mut Vec::default()));
        assert_eq!(versions(&replaced), [(4, Some(b"4".as_slice()))]);
        assert_eq!(replaced.stale_version(), None);
    }

    #[test]
    fn encode_then_decode_a_compressed_run() {
        let run: ValueRun = ValueRun::of_bytes(BlockId::new(9), &[1; 5000], true);
        let mut new_run = |_: &[u8], _: u64, _: &[u8]| run;
        let entry: LeafEntry = LeafEntry::new(b"key".to_vec(), 1, vec![2; 9000]);
        let mut buffer: Vec<u8> = Vec::default();
        entry.encode(0, &mut buffer, &mut new_run);
        assert_eq!(buffer.len(), entry.encoded_len());
        let entry: LeafEntry = LeafEntry::decode(&mut buffer.as_slice(), &[]).unwrap();
        assert_eq!(entry.runs().collect::<Vec<ValueRun>>(), [run]);
        let mut again: Vec<u8> = Vec::default();
        entry.encode(0, &mut again, &mut no_run);
        assert_eq!(again, buffer);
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
        let mut bad_order: Vec<u8> = Vec::default();
        Encoding::put_bytes(&mut bad_order, b"k");
        Encoding::put_number(&mut bad_order, 2);
        Encoding::put_number(&mut bad_order, 1);
        bad_order.push(Version::DELETE);
        Encoding::put_number(&mut bad_order, 2);
        bad_order.push(Version::DELETE);
        let mut oversized_inline: Vec<u8> = Vec::default();
        Encoding::put_bytes(&mut oversized_inline, b"k");
        Encoding::put_number(&mut oversized_inline, 1);
        Encoding::put_number(&mut oversized_inline, 1);
        oversized_inline.push(Version::VALUE);
        Encoding::put_bytes(&mut oversized_inline, &vec![0; LeafEntry::MAX_INLINE + 1]);
        let mut huge_count: Vec<u8> = Vec::default();
        Encoding::put_bytes(&mut huge_count, b"k");
        Encoding::put_number(&mut huge_count, u64::MAX);
        let test_cases: &[(&str, &[u8])] = &[
            ("no versions", &no_versions),
            ("huge version count", &huge_count),
            ("bad tag", &bad_tag),
            ("unsorted versions", &bad_order),
            ("oversized inline value", &oversized_inline),
        ];
        for (name, bytes) in test_cases {
            assert_eq!(
                LeafEntry::decode(&mut &bytes[..], &[]),
                None,
                "case: {name}"
            );
        }
    }
}
