use crate::IndexStore;
use crate::disk::{BlockId, Tree, TreeImage};

/// The new blocks of a [TreeImage] whose checkpoint is being written.
///
/// # Note
/// - If it's dropped before the image is saved, the tree retires the blocks.
/// - So the blocks of a failed or dropped checkpoint are freed after the next one.
#[derive(Debug)]
pub(crate) struct PendingImage<'a> {
    store: &'a IndexStore<Tree>,
    blocks: Vec<BlockId>,
}

impl<'a> PendingImage<'a> {
    //! Construction

    /// Creates the [PendingImage] of the `image` of the tree of the `store`.
    pub(crate) fn new(store: &'a IndexStore<Tree>, image: &TreeImage) -> Self {
        Self {
            store,
            blocks: image.blocks(),
        }
    }
}

impl PendingImage<'_> {
    //! Save

    /// Saves the `image` in the tree, once its checkpoint is on disk.
    ///
    /// # Note
    /// - It gives the blocks that no checkpoint on disk names now, which are free.
    /// - The `image` is the one this was created with.
    pub(crate) fn save(mut self, image: TreeImage) -> Vec<BlockId> {
        self.blocks.clear();
        self.store.write().save(image)
    }
}

impl PendingImage<'_> {
    //! Early Writes

    /// Saves the early `image` in the tree, once its pages are written.
    ///
    /// # Note
    /// - The `image` is the one this was created with.
    pub(crate) fn save_early(mut self, image: TreeImage) {
        self.blocks.clear();
        self.store.write().save_early(image);
    }
}

impl Drop for PendingImage<'_> {
    fn drop(&mut self) {
        if !self.blocks.is_empty() {
            let blocks: Vec<BlockId> = std::mem::take(&mut self.blocks);
            self.store.write().retire(blocks);
        }
    }
}
