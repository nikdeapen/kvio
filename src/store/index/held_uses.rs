use crate::{Index, IndexStore};

/// A hold of the parts of the index of an [IndexStore] that were used at a time or later.
///
/// # Note
/// - The parts stay in memory until this is dropped, so a read that loads one keeps the others.
/// - Drop it without a lock on the index, since it takes one to release the hold.
#[derive(Debug)]
pub(crate) struct HeldUses<'a, I: Index> {
    store: &'a IndexStore<I>,
    time: u64,
}

impl<'a, I: Index> HeldUses<'a, I> {
    //! Construction

    /// Creates the [HeldUses] of the parts of the `store` used at the `time` or later.
    ///
    /// # Note
    /// - The `time` is the one that a read marked its uses with. See [Index::use_time].
    pub(crate) fn new(store: &'a IndexStore<I>, time: u64) -> Self {
        store.write().hold(time);
        Self { store, time }
    }
}

impl<I: Index> Drop for HeldUses<'_, I> {
    fn drop(&mut self) {
        self.store.write().release(self.time);
    }
}
