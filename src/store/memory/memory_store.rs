use crate::memory::{MemorySnapshot, MemoryTransaction, State};
use crate::transact::Isolation;
use crate::{Error, Store};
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
