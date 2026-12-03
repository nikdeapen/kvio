use crate::transact::Isolation;
use crate::{Direction, Index, IndexTransaction, KeyRange, KeyWrites};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The committed entries of a store behind a lock, which its transactions share.
#[derive(Debug, Default)]
pub(crate) struct IndexStore<I> {
    index: RwLock<I>,
    savepoints: AtomicU64,
}

impl<I: Index> IndexStore<I> {
    //! Construction

    /// Creates the [IndexStore] of the `index`.
    pub(crate) fn new(index: I) -> Self {
        Self {
            index: RwLock::new(index),
            savepoints: AtomicU64::default(),
        }
    }
}

impl<I: Index> IndexStore<I> {
    //! Locks

    /// Locks the index for reading.
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, I> {
        self.index.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Locks the index for writing.
    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, I> {
        self.index.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<I: Index> IndexStore<I> {
    //! Properties

    /// Gets the sequence number of the last commit.
    pub(crate) fn sequence(&self) -> u64 {
        self.read().version()
    }

    /// Gets the sequence number of the last commit, with a copy of every key and its value.
    pub(crate) fn entries(&self) -> (u64, BTreeMap<Vec<u8>, Vec<u8>>) {
        let index: RwLockReadGuard<I> = self.read();
        let entries: BTreeMap<Vec<u8>, Vec<u8>> = index
            .range(Bound::Unbounded, Bound::Unbounded, Direction::Forward)
            .map(|(key, entry)| (key.to_vec(), entry.value.to_vec()))
            .collect();
        (index.version(), entries)
    }
}

impl<I: Index> IndexStore<I> {
    //! Transactions

    /// Begins a transaction with the `isolation`.
    pub(crate) fn begin(&self, isolation: Isolation) -> IndexTransaction<'_, I> {
        match isolation {
            Isolation::Serializable => IndexTransaction::new(self, isolation),
        }
    }

    /// Makes the id of a new savepoint. No two savepoints of the store share an id.
    pub(super) fn next_savepoint_id(&self) -> u64 {
        self.savepoints.fetch_add(1, Ordering::Relaxed)
    }
}

impl<I: Index> IndexStore<I> {
    //! Replay

    /// Applies a commit at the `sequence` number. It deletes the `ranges`, then writes the `keys`.
    ///
    /// # Note
    /// - It is for a store that replays the commits of its log.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    pub(crate) fn replay(&self, sequence: u64, ranges: Vec<KeyRange>, keys: KeyWrites) {
        self.write().apply(sequence, ranges, keys);
    }
}
