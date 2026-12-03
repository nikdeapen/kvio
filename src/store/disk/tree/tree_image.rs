use crate::Error;
use crate::disk::{BlockChain, BlockFile, BlockId, PageImage, ValueImage};

/// The pages and large values of a [Tree](crate::disk::Tree) that a checkpoint writes.
///
/// # Note
/// - It's of the tree as of a version.
/// - Its pages are the ones that changed since they were saved, each in new blocks.
/// - An inner page names the new blocks of its children that changed, and the old ones of the rest.
/// - Its values are the large values of its pages that no checkpoint wrote, each in a new run.
#[derive(Debug)]
pub(crate) struct TreeImage {
    version: u64,
    root: BlockId,
    pages: Vec<PageImage>,
    values: Vec<ValueImage>,

    /// The tree's clock when the pages were encoded.
    clock: u64,

    /// The number of blocks that the tree had retired then.
    retired: usize,
}

impl TreeImage {
    //! Construction

    /// Creates the [TreeImage] of a tree as of the `version`, with no pages yet.
    ///
    /// # Note
    /// - The tree's `clock` and its number of `retired` blocks are from when its pages are encoded.
    /// - Its root is set once its pages are encoded. See [TreeImage::set_root].
    pub(crate) fn new(version: u64, clock: u64, retired: usize) -> Self {
        Self {
            version,
            root: BlockId::new(0),
            pages: Vec::default(),
            values: Vec::default(),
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

    /// Gets the large values.
    #[cfg(test)]
    pub(crate) fn values(&self) -> &[ValueImage] {
        &self.values
    }

    /// Gets the tree's clock when the pages were encoded.
    pub(crate) fn clock(&self) -> u64 {
        self.clock
    }

    /// Gets the number of blocks that the tree had retired when the pages were encoded.
    pub(crate) fn retired(&self) -> usize {
        self.retired
    }

    /// Gets the new blocks of the pages and the large values.
    pub(crate) fn blocks(&self) -> Vec<BlockId> {
        let pages = self
            .pages
            .iter()
            .flat_map(|page| page.blocks.iter().copied());
        let values = self.values.iter().flat_map(|value| value.run.blocks());
        pages.chain(values).collect()
    }
}

impl TreeImage {
    //! Change

    /// Sets the first block of the root page.
    pub(crate) fn set_root(&mut self, root: BlockId) {
        self.root = root;
    }

    /// Adds the `page`.
    pub(crate) fn add_page(&mut self, page: PageImage) {
        self.pages.push(page);
    }

    /// Adds the large `value`.
    pub(crate) fn add_value(&mut self, value: ValueImage) {
        self.values.push(value);
    }
}

impl TreeImage {
    //! Conversion

    /// Converts the image into its pages and its large values.
    pub(crate) fn into_parts(self) -> (Vec<PageImage>, Vec<ValueImage>) {
        (self.pages, self.values)
    }
}

impl TreeImage {
    //! Write

    /// Writes the large values and the pages to their blocks of the `file`, and syncs them.
    ///
    /// # Note
    /// - An image without pages writes nothing.
    pub(crate) async fn write(&self, file: &impl BlockFile) -> Result<(), Error> {
        if self.pages.is_empty() {
            return Ok(());
        }
        for value in &self.values {
            value.run.write(file, &value.bytes).await?;
        }
        for page in &self.pages {
            BlockChain::write(file, &page.blocks, &page.bytes).await?;
        }
        file.sync().await
    }
}
