use crate::disk::{BlockId, PageId, PageImage, TreeImage, ValueImage};

/// The save of a [TreeImage] in its tree, made a part at a time.
///
/// # Note
/// - The tree is locked for each part, so reads and commits go on between two parts.
/// - See [Tree::start_save](crate::disk::Tree::start_save).
#[derive(Debug)]
pub(crate) struct ImageSave {
    /// The tree's clock when the image's pages were encoded.
    clock: u64,

    /// The number of blocks that were retired before the image was made.
    retired: usize,

    /// The pages that are yet to be saved, each with its new blocks.
    pages: Vec<(PageId, Vec<BlockId>)>,

    /// The large values that are yet to be saved, without their bytes.
    values: Vec<ValueImage>,

    /// The blocks that no checkpoint on disk names now, which are free.
    free: Vec<BlockId>,
}

impl ImageSave {
    //! Constants

    /// The number of pages that a part of a save gives their new blocks.
    pub(crate) const PART_PAGES: usize = 1024;
}

impl ImageSave {
    //! Construction

    /// Creates the [ImageSave] of the `image`, once its checkpoint is on disk.
    ///
    /// # Note
    /// - It drops the encoded bytes, so they aren't dropped while the tree is locked.
    pub(crate) fn new(image: TreeImage) -> Self {
        let (clock, retired): (u64, usize) = (image.clock(), image.retired());
        let (pages, mut values): (Vec<PageImage>, Vec<ValueImage>) = image.into_parts();
        // Reverse so `take_pages` pops leaves before their ancestors, keeping the tree closed.
        let pages: Vec<(PageId, Vec<BlockId>)> = pages
            .into_iter()
            .rev()
            .map(|page| (page.id, page.blocks))
            .collect();
        for value in &mut values {
            value.bytes = Vec::default();
        }
        Self {
            clock,
            retired,
            pages,
            values,
            free: Vec::default(),
        }
    }
}

impl ImageSave {
    //! Properties

    /// Gets the tree's clock when the image's pages were encoded.
    pub(crate) fn clock(&self) -> u64 {
        self.clock
    }

    /// Gets the number of blocks that were retired before the image was made.
    pub(crate) fn retired(&self) -> usize {
        self.retired
    }

    /// Checks whether each page is saved.
    pub(crate) fn is_done(&self) -> bool {
        self.pages.is_empty()
    }
}

impl ImageSave {
    //! Parts

    /// Takes the large values, which are yet to be saved.
    pub(crate) fn take_values(&mut self) -> Vec<ValueImage> {
        std::mem::take(&mut self.values)
    }

    /// Takes up to `count` of the pages that are yet to be saved, each with its new blocks.
    pub(crate) fn take_pages(&mut self, count: usize) -> Vec<(PageId, Vec<BlockId>)> {
        let rest: usize = self.pages.len().saturating_sub(count);
        self.pages.split_off(rest)
    }

    /// Adds the free `blocks`.
    pub(crate) fn add_free(&mut self, blocks: Vec<BlockId>) {
        self.free.extend(blocks);
    }
}

impl ImageSave {
    //! Conversion

    /// Converts the save into the blocks that no checkpoint on disk names now, which are free.
    pub(crate) fn into_free(self) -> Vec<BlockId> {
        self.free
    }
}
