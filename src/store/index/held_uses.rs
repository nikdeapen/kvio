use crate::{Index, IndexStore};

/// A hold of the parts of the index of an [IndexStore] that were used after a count of uses.
///
/// # Note
/// - The parts stay in memory until this is dropped, so a read that loads one keeps the others.
/// - Drop it without a lock on the index, since it takes one to release the hold.
#[derive(Debug)]
pub(crate) struct HeldUses<'a, I: Index> {
    store: &'a IndexStore<I>,
    uses: u64,
}

impl<'a, I: Index> HeldUses<'a, I> {
    //! Construction

    /// Creates the [HeldUses] of the parts of the `store` used after the `uses` count.
    ///
    /// # Note
    /// - Take the count before the parts are used. See [Index::uses].
    pub(crate) fn new(store: &'a IndexStore<I>, uses: u64) -> Self {
        store.write().hold(uses);
        Self { store, uses }
    }
}

impl<I: Index> Drop for HeldUses<'_, I> {
    fn drop(&mut self) {
        self.store.write().release(self.uses);
    }
}
