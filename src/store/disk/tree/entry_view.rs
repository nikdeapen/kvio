use crate::disk::{Encoding, LeafEntry, NewRun, ValueRun, VersionOf};
use crate::{IndexEntry, IndexValue};

/// An entry of a [LeafPage](crate::disk::LeafPage) in either of its forms.
#[derive(Copy, Clone, Debug)]
pub(crate) enum EntryView<'a> {
    /// An entry of a page in its changeable form.
    Entry(&'a LeafEntry),

    /// An entry of a packed page: its key, then its body. See [LeafEntry::take_parts].
    Packed { key: &'a [u8], body: &'a [u8] },
}

impl<'a> EntryView<'a> {
    //! Properties

    /// Gets the key.
    pub(crate) fn key(self) -> &'a [u8] {
        match self {
            Self::Entry(entry) => &entry.key,
            Self::Packed { key, .. } => key,
        }
    }

    /// Gets the versions, newest first.
    pub(crate) fn versions(self) -> impl Iterator<Item = VersionOf<'a>> {
        let (entry, body): (Option<&LeafEntry>, &[u8]) = match self {
            Self::Entry(entry) => (Some(entry), &[]),
            Self::Packed { body, .. } => (None, body),
        };
        let from_entry = entry
            .into_iter()
            .flat_map(|entry| (0..).map_while(|index| entry.version_at(index)));
        from_entry.chain(LeafEntry::versions_of(body))
    }

    /// Gets the value of the key as of the `version`, unless it had none then.
    pub(crate) fn at(self, version: u64) -> Option<IndexEntry<'a, ValueRun>> {
        let (found, value): VersionOf = self.versions().find(|(found, _)| *found <= version)?;
        Some(IndexEntry {
            version: found,
            value: value?,
        })
    }

    /// Gets the version of the newest commit that wrote the key.
    pub(crate) fn newest(self) -> Option<u64> {
        self.versions().next().map(|(version, _)| version)
    }

    /// Gets the lowest horizon at which pruning drops a version, if any version can be dropped.
    ///
    /// # Note
    /// - It's the version before the oldest, or zero for a lone delete. See [LeafEntry::stale_version].
    pub(crate) fn stale_version(self) -> Option<u64> {
        let (mut count, mut before_last, mut last): (usize, u64, u64) = (0, 0, 0);
        let mut is_delete: bool = false;
        for (version, value) in self.versions() {
            if count == 0 {
                is_delete = value.is_none();
            }
            (count, before_last, last) = (count + 1, last, version);
        }
        match count {
            0 => None,
            1 => is_delete.then_some(0),
            _ => Some(before_last),
        }
    }

    /// Gets the runs of the large values that a checkpoint wrote.
    pub(crate) fn runs(self) -> impl Iterator<Item = ValueRun> {
        self.versions().filter_map(|(_, value)| match value {
            Some(IndexValue::Stored(run)) => Some(run),
            _ => None,
        })
    }

    /// Collects the runs whose first block is at or above the `min_block`, with the key and version.
    pub(crate) fn stored_runs_from(self, min_block: u64, out: &mut Vec<(Vec<u8>, u64, ValueRun)>) {
        for (version, value) in self.versions() {
            if let Some(IndexValue::Stored(run)) = value
                && run.first().index() >= min_block
            {
                out.push((self.key().to_vec(), version, run));
            }
        }
    }

    /// Gets the length of the encoded entry.
    pub(crate) fn encoded_len(self) -> usize {
        match self {
            Self::Entry(entry) => entry.encoded_len(),
            Self::Packed { key, body } => LeafEntry::OVERHEAD - 8 + key.len() + body.len(),
        }
    }
}

impl EntryView<'_> {
    //! Conversions

    /// Gets the entry in its changeable form.
    pub(crate) fn to_entry(self) -> LeafEntry {
        match self {
            Self::Entry(entry) => entry.clone(),
            Self::Packed { key, body } => LeafEntry::from_parts(key.to_vec(), body),
        }
    }

    /// Appends the encoded entry to the `buffer`. See [LeafEntry::encode].
    ///
    /// # Panics
    /// - If the key is shorter than the `prefix`.
    pub(crate) fn encode(self, prefix: usize, buffer: &mut Vec<u8>, new_run: &mut NewRun<'_>) {
        match self {
            Self::Entry(entry) => entry.encode(prefix, buffer, new_run),
            Self::Packed { key, body } => {
                Encoding::put_bytes(buffer, &key[prefix..]);
                buffer.extend_from_slice(body);
            }
        }
    }
}

impl PartialEq for EntryView<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key() && self.versions().eq(other.versions())
    }
}

impl Eq for EntryView<'_> {}
