use crate::store::index::RecentWrites;
use crate::transact::Isolation;
use crate::{Error, HeldUses, Index, IndexTransaction, KeyRange, KeyWrites, ReadStop};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The next savepoint id across every store in the process.
static NEXT_SAVEPOINT: AtomicU64 = AtomicU64::new(1);

/// The index and recent commit keys protected by the store's lock.
#[derive(Debug)]
struct State<I> {
    index: I,
    recent: RecentWrites,
}

/// A shared read guard for the index of an [IndexStore].
pub(crate) struct IndexRead<'a, I> {
    guard: RwLockReadGuard<'a, State<I>>,
}

/// An exclusive write guard for the index of an [IndexStore].
pub(crate) struct IndexWrite<'a, I> {
    guard: RwLockWriteGuard<'a, State<I>>,
}

impl<I> Deref for IndexRead<'_, I> {
    type Target = I;

    fn deref(&self) -> &I {
        &self.guard.index
    }
}

impl<I> Deref for IndexWrite<'_, I> {
    type Target = I;

    fn deref(&self) -> &I {
        &self.guard.index
    }
}

impl<I> DerefMut for IndexWrite<'_, I> {
    fn deref_mut(&mut self) -> &mut I {
        &mut self.guard.index
    }
}

impl<I> IndexRead<'_, I> {
    //! Properties

    /// Gets the keys that the recent commits wrote.
    pub(super) fn recent(&self) -> &RecentWrites {
        &self.guard.recent
    }
}

impl<I> IndexWrite<'_, I> {
    //! Properties

    /// Gets the keys that the recent commits wrote.
    pub(super) fn recent(&self) -> &RecentWrites {
        &self.guard.recent
    }

    /// Splits the guard into mutable references to the index and recent commit keys.
    pub(super) fn split_mut(&mut self) -> (&mut I, &mut RecentWrites) {
        let state: &mut State<I> = &mut self.guard;
        (&mut state.index, &mut state.recent)
    }
}

/// The committed entries of a store behind a lock, which its transactions share.
///
/// # Note
/// - The index's version is kept beside the lock as well, so a transaction begins without it.
#[derive(Debug)]
pub(crate) struct IndexStore<I> {
    state: RwLock<State<I>>,

    /// The version of the index, as of the last commit applied to it.
    version: AtomicU64,
}

/// The ranges and keys of a commit that is yet to be applied.
type Pending = Option<(Vec<KeyRange>, KeyWrites)>;

impl<I: Index> IndexStore<I> {
    //! Construction

    /// Creates the [IndexStore] of the `index`.
    pub(crate) fn new(index: I) -> Self {
        let version: AtomicU64 = AtomicU64::new(index.version());
        let state: State<I> = State {
            index,
            recent: RecentWrites::default(),
        };
        Self {
            state: RwLock::new(state),
            version,
        }
    }
}

impl<I: Index + Default> Default for IndexStore<I> {
    fn default() -> Self {
        Self::new(I::default())
    }
}

impl<I: Index> IndexStore<I> {
    //! Locks

    /// Locks the index for reading.
    pub(crate) fn read(&self) -> IndexRead<'_, I> {
        IndexRead {
            guard: self.state.read().expect("index lock poisoned"),
        }
    }

    /// Locks the index for reading, unless the lock is poisoned.
    pub(crate) fn try_read(&self) -> Option<IndexRead<'_, I>> {
        self.state.read().ok().map(|guard| IndexRead { guard })
    }

    /// Locks the index for writing.
    pub(crate) fn write(&self) -> IndexWrite<'_, I> {
        IndexWrite {
            guard: self.state.write().expect("index lock poisoned"),
        }
    }

    /// Locks the index for writing, unless the lock is poisoned.
    pub(crate) fn try_write(&self) -> Option<IndexWrite<'_, I>> {
        self.state.write().ok().map(|guard| IndexWrite { guard })
    }
}

impl<I: Index> IndexStore<I> {
    //! Properties

    /// Gets the sequence number of the last commit.
    ///
    /// # Note
    /// - It takes no lock. A commit's number is here before the commit returns.
    pub(crate) fn sequence(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Checks whether any transaction holds recent commit writes.
    #[cfg(test)]
    pub(crate) fn has_later_holders(&self) -> bool {
        self.read().recent().is_held()
    }
}

impl<I: Index> IndexStore<I> {
    //! Commits

    /// Applies a commit at the `sequence` number to the `index`, and keeps its version beside it.
    ///
    /// # Note
    /// - The `index` is the store's index, locked for writing.
    /// - The commit deletes the `ranges`, then writes the `keys`.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    /// - If a part that the commit needs is yet to be loaded. See [Index::missing].
    pub(super) fn apply(
        &self,
        index: &mut I,
        sequence: u64,
        ranges: Vec<KeyRange>,
        keys: KeyWrites,
    ) {
        index.apply(sequence, ranges, keys);
        self.version.store(sequence, Ordering::Release);
    }
}

impl<I: Index> IndexStore<I> {
    //! Loads

    /// Loads the `missing` part of the index from the `file`, and adds it.
    ///
    /// # Errors
    /// - The error of the load.
    pub(crate) async fn load(&self, file: &I::File, missing: I::Missing) -> Result<(), Error> {
        let loaded: I::Loaded = I::load(file, missing).await?;
        self.write().add_loaded(loaded);
        Ok(())
    }

    /// Makes the `attempt` again until it doesn't stop at a missing part of the index.
    ///
    /// # Note
    /// - Each missing part is loaded from the `file` before the next attempt.
    /// - The parts that an attempt used stay in memory until the next one, so each gets further.
    ///
    /// # Errors
    /// - The error that the attempt failed with, or that a load failed with.
    pub(crate) async fn retry<T>(
        &self,
        file: &I::File,
        mut attempt: impl FnMut() -> Result<T, ReadStop<I::Missing>>,
    ) -> Result<T, Error> {
        let mut held: Option<HeldUses<I>> = None;
        loop {
            let missing: I::Missing = match attempt() {
                Ok(value) => return Ok(value),
                Err(ReadStop::Failed(error)) => return Err(error),
                Err(ReadStop::Missing(missing)) => missing,
            };
            let time: u64 = I::use_time(&missing);
            match &mut held {
                Some(held) => held.replace(time),
                None => held = Some(HeldUses::new(self, time)),
            }
            self.load(file, missing).await?;
        }
    }
}

impl<I: Index> IndexStore<I> {
    //! Transactions

    /// Begins a transaction with the `isolation`, which loads the parts it needs from the `file`.
    pub(crate) fn begin<'a>(
        &'a self,
        isolation: Isolation,
        file: &'a I::File,
    ) -> IndexTransaction<'a, I> {
        match isolation {
            Isolation::Serializable => IndexTransaction::new(self, isolation, file),
        }
    }

    /// Makes the id of a new savepoint. No two savepoints in the process share an id.
    pub(super) fn next_savepoint_id(&self) -> u64 {
        NEXT_SAVEPOINT.fetch_add(1, Ordering::Relaxed)
    }
}

impl<I: Index> IndexStore<I> {
    //! Replay

    /// Applies a commit at the `sequence` number. It deletes the `ranges`, then writes the `keys`.
    ///
    /// # Note
    /// - It is for a store that replays the commits of its log.
    /// - It loads the parts that the commit needs from the `file` first.
    ///
    /// # Errors
    /// - The error of a load.
    ///
    /// # Panics
    /// - If the `sequence` isn't the one after the last commit.
    pub(crate) async fn replay(
        &self,
        file: &I::File,
        sequence: u64,
        ranges: Vec<KeyRange>,
        keys: KeyWrites,
    ) -> Result<(), Error> {
        let mut pending: Pending = Some((ranges, keys));
        self.retry(file, || self.apply_loaded(sequence, &mut pending))
            .await
    }

    /// Applies the `pending` commit at the `sequence` number, if the index has the parts it needs.
    ///
    /// # Errors
    /// - [ReadStop::Missing] with a part that the commit needs, which is yet to be loaded.
    fn apply_loaded(
        &self,
        sequence: u64,
        pending: &mut Pending,
    ) -> Result<(), ReadStop<I::Missing>> {
        let mut index: IndexWrite<I> = self.write();
        if let Some((ranges, keys)) = pending.as_ref()
            && let Some(missing) = index.missing(ranges, keys.keys().map(Vec::as_slice))
        {
            return Err(ReadStop::Missing(missing));
        }
        if let Some((ranges, keys)) = pending.take() {
            self.apply(&mut index, sequence, ranges, keys);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PinnedVersion;
    use crate::memory::MemoryIndex;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn poisoned_lock_panics_instead_of_continuing() {
        let store: IndexStore<MemoryIndex> = IndexStore::default();
        let held: HeldUses<'_, MemoryIndex> = HeldUses::new(&store, 0);
        let pinned: PinnedVersion<'_, MemoryIndex> = PinnedVersion::new(&store, &*store.read());
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _guard: IndexWrite<'_, MemoryIndex> = store.write();
            panic!("mutation panic");
        }));
        assert!(panicked.is_err());
        assert!(store.try_read().is_none());
        assert!(store.try_write().is_none());
        drop(held);
        drop(pinned);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = store.read();
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = store.write();
            }))
            .is_err()
        );
    }
}
