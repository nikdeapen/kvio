use crate::memory::State;
use std::collections::BTreeMap;

/// What a [MemoryTransaction](crate::memory::MemoryTransaction) read from the store.
#[derive(Debug, Default)]
pub(super) struct Reads {
    /// The version of each key read. A missing key has no version.
    keys: BTreeMap<Vec<u8>, Option<u64>>,
}

impl Reads {
    //! Add

    /// Adds the read of the `key`, unless the key was read before.
    pub(super) fn add_key(&mut self, key: &[u8], version: Option<u64>) {
        if !self.keys.contains_key(key) {
            self.keys.insert(key.to_vec(), version);
        }
    }
}

impl Reads {
    //! Validation

    /// Checks whether the reads still match the `state`.
    pub(super) fn is_match(&self, state: &State) -> bool {
        self.keys
            .iter()
            .all(|(key, version)| state.get(key).map(|entry| entry.version) == *version)
    }
}
