use crate::store::index::RecentWrites;
use crate::transact::Isolation;
use crate::{Direction, Error, HeldUses, Index, IndexTransaction, KeyRange, KeyWrites, ReadStop};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The next savepoint id across every store in the process.
static NEXT_SAVEPOINT: AtomicU64 = AtomicU64::new(1);

/// The committed entries of a store behind a lock, which its transactions share.
///
/// # Note
/// - The index's version is kept beside the lock as well, so a transaction begins without it.
#[derive(Debug)]
pub(crate) struct IndexStore<I> {
    index: RwLock<I>,

    /// The version of the index, as of the last commit applied to it.
    version: AtomicU64,

    recent: RecentWrites,
}

/// The ranges and keys of a commit that is yet to be applied.
type Pending = Option<(Vec<KeyRange>, KeyWrites)>;

impl<I: Index> IndexStore<I> {
    //! Construction

    /// Creates the [IndexStore] of the `index`.
    pub(crate) fn new(index: I) -> Self {
        Self {
            version: AtomicU64::new(index.version()),
            index: RwLock::new(index),
            recent: RecentWrites::default(),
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

    /// Gets the keys that the recent commits wrote.
    pub(super) fn recent(&self) -> &RecentWrites {
        &self.recent
    }

    /// Gets the sequence number of the last commit.
    ///
    /// # Note
    /// - It takes no lock. A commit's number is here before the commit returns.
    pub(crate) fn sequence(&self) -> u64 {
        self.version.load(Ordering::Acquire)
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

impl<I: Index<Missing = Infallible, Stored = Infallible>> IndexStore<I> {
    //! Copies

    /// Gets the sequence number of the last commit, with a copy of every key and its value.
    pub(crate) fn entries(&self) -> (u64, BTreeMap<Vec<u8>, Vec<u8>>) {
        let index: RwLockReadGuard<I> = self.read();
        let entries = index.range(Bound::Unbounded, Bound::Unbounded, Direction::Forward);
        let entries: BTreeMap<Vec<u8>, Vec<u8>> = entries
            .map(|Ok((key, entry))| (key.to_vec(), entry.value.bytes().to_vec()))
            .collect();
        (index.version(), entries)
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
        let mut index: RwLockWriteGuard<I> = self.write();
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
