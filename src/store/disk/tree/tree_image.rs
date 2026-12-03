use crate::Error;
use crate::disk::{BlockChain, BlockFile, BlockId, PageImage};

/// The pages of a [Tree](crate::disk::Tree) that a checkpoint writes, as of a version of the tree.
///
/// # Note
/// - Its pages are the ones that changed since they were saved, each in new blocks.
/// - Each inner page names the new blocks of its children that changed, and the old blocks of the
///   others.
#[derive(Debug)]
pub(crate) struct TreeImage {
    version: u64,
    root: BlockId,
    pages: Vec<PageImage>,

    /// The tree's clock when the pages were encoded.
    clock: u64,

    /// The number of blocks that the tree had retired then.
    retired: usize,
}

impl TreeImage {
    //! Construction

    /// Creates the [TreeImage] of the `pages` as of the `version`, with the first block of the
    /// `root` page.
    ///
    /// # Note
    /// - The tree's `clock` and its number of `retired` blocks are from when the pages were encoded.
    pub(crate) fn new(
        version: u64,
        root: BlockId,
        pages: Vec<PageImage>,
        clock: u64,
        retired: usize,
    ) -> Self {
        Self {
            version,
            root,
            pages,
            clock,
            retired,
        }
    }
}

impl TreeImage {
    //! Properties

    /// Gets the version that the pages are as of.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// Gets the first block of the root page.
    pub(crate) fn root(&self) -> BlockId {
        self.root
    }

    /// Gets the pages.
    #[cfg(test)]
    pub(crate) fn pages(&self) -> &[PageImage] {
        &self.pages
    }

    /// Gets the tree's clock when the pages were encoded.
    pub(crate) fn clock(&self) -> u64 {
        self.clock
    }

    /// Gets the number of blocks that the tree had retired when the pages were encoded.
    pub(crate) fn retired(&self) -> usize {
        self.retired
    }

    /// Gets the new blocks of the pages.
    pub(crate) fn blocks(&self) -> Vec<BlockId> {
        let blocks = self.pages.iter().flat_map(|page| page.blocks.iter());
        blocks.copied().collect()
    }
}

impl TreeImage {
    //! Conversion

    /// Converts the image into its pages.
    pub(crate) fn into_pages(self) -> Vec<PageImage> {
        self.pages
    }
}

impl TreeImage {
    //! Write

    /// Writes the pages to their blocks of the `file`, and syncs them.
    ///
    /// # Note
    /// - An image without pages writes nothing.
    pub(crate) async fn write(&self, file: &impl BlockFile) -> Result<(), Error> {
        if self.pages.is_empty() {
            return Ok(());
        }
        for page in &self.pages {
            BlockChain::write(file, &page.blocks, &page.bytes).await?;
        }
        file.sync().await
    }
}
