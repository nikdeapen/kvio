use crate::{Index, IndexStore};

/// A version of the index of an [IndexStore] that is pinned until this is dropped.
///
/// # Note
/// - The index keeps the values that a read as of the version sees, and their places in its file.
/// - Drop it without a lock on the index, since it takes one to unpin the version.
#[derive(Debug)]
pub(crate) struct PinnedVersion<'a, I: Index> {
    store: &'a IndexStore<I>,
    version: u64,
}

impl<'a, I: Index> PinnedVersion<'a, I> {
    //! Construction

    /// Creates the [PinnedVersion] of the `index` of the `store`, by pinning its current version.
    ///
    /// # Note
    /// - The `index` is the store's index, under a lock.
    pub(crate) fn new(store: &'a IndexStore<I>, index: &I) -> Self {
        let version: u64 = index.pin();
        Self { store, version }
    }
}

impl<I: Index> PinnedVersion<'_, I> {
    //! Properties

    /// Gets the version that reads can still ask the index for.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }
}

impl<I: Index> Drop for PinnedVersion<'_, I> {
    fn drop(&mut self) {
        if let Some(index) = self.store.try_read() {
            index.unpin(self.version);
        }
    }
}
