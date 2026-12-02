use std::collections::BTreeMap;
use std::ops::Bound;

/// The value written to each key. A deleted key has no value.
pub(super) type KeyWrites = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// What a [MemoryTransaction](crate::memory::MemoryTransaction) wrote, to apply on commit.
#[derive(Debug, Default)]
pub(super) struct Writes {
    keys: KeyWrites,
}

impl Writes {
    //! Add

    /// Adds the set of the `key` to the `value`.
    pub(super) fn add_set(&mut self, key: &[u8], value: &[u8]) {
        self.keys.insert(key.to_vec(), Some(value.to_vec()));
    }

    /// Adds the delete of the `key`.
    pub(super) fn add_delete(&mut self, key: &[u8]) {
        self.keys.insert(key.to_vec(), None);
    }
}

impl Writes {
    //! Properties

    /// Checks whether nothing was written.
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Gets what was written to the `key`.
    ///
    /// # Note
    /// - A key that wasn't written gives nothing. A deleted key gives no value.
    pub(super) fn get(&self, key: &[u8]) -> Option<Option<&Vec<u8>>> {
        self.keys.get(key).map(Option::as_ref)
    }

    /// Gets the written keys between the `start` and the `end`, in key order.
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

    /// Converts the writes to the written keys.
    pub(super) fn into_keys(self) -> KeyWrites {
        self.keys
    }
}
