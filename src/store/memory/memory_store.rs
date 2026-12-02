use crate::memory::{KeyRange, KeyWrites, MemorySnapshot, MemoryTransaction, State};
use crate::transact::Isolation;
use crate::{Error, Store};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A key-value store held in memory.
///
/// # Note
/// - It is an example only and not optimized for performance.
/// - Its commits are never durable.
#[derive(Debug, Default)]
pub struct MemoryStore {
    state: RwLock<State>,
    savepoints: AtomicU64,
}

impl MemoryStore {
    //! Construction

    /// Creates the [MemoryStore].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates the [MemoryStore] with the `values`, as of the commit with the `sequence` number.
    ///
    /// # Note
    /// - It is for a store that loads an image of its entries.
    pub(crate) fn from_values(sequence: u64, values: BTreeMap<Vec<u8>, Vec<u8>>) -> Self {
        Self {
            state: RwLock::new(State::new(sequence, values)),
            savepoints: AtomicU64::default(),
        }
    }
}

impl MemoryStore {
    //! Locks

    /// Locks the state for reading.
    pub(super) fn read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Locks the state for writing.
    pub(super) fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MemoryStore {
    //! Savepoints

    /// Makes the id of a new savepoint. No two savepoints of the store share an id.
    pub(super) fn next_savepoint_id(&self) -> u64 {
        self.savepoints.fetch_add(1, Ordering::Relaxed)
    }
}

impl MemoryStore {
    //! Replay

    /// Applies a commit at the `sequence` number. It deletes the `ranges`, then writes the `keys`.
    ///
    /// # Note
    /// - It is for a store that replays the commits of its log.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    pub(crate) fn replay(&self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        self.write().apply_parts(sequence, ranges, keys);
    }
}

impl Store for MemoryStore {
    type Transaction<'a> = MemoryTransaction<'a>;
    type Snapshot<'a> = MemorySnapshot;

    fn begin_with_isolation(&self, isolation: Isolation) -> MemoryTransaction<'_> {
        match isolation {
            Isolation::Serializable => MemoryTransaction::new(self, isolation),
        }
    }

    fn snapshot(&self) -> MemorySnapshot {
        let state: RwLockReadGuard<State> = self.read();
        MemorySnapshot::new(state.version(), state.entries())
    }

    fn sequence(&self) -> u64 {
        self.read().version()
    }

    async fn sync(&self) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    crate::store::suite::store_suite!(MemoryStore::new());
}
