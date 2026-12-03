use crate::Error;
use crate::disk::{BlockChain, BlockFile, BlockId, FreeMap, PageImage, ValueImage};

/// What a checkpoint of a [Tree](crate::disk::Tree) writes.
///
/// # Note
/// - It's of the tree as of a version.
/// - Its pages are the ones that changed since they were saved, each in new blocks.
/// - An inner page names the new blocks of its children that changed, and the old ones of the rest.
/// - Its values are the large values of its pages that no checkpoint wrote, each in a new run.
/// - Its map is of the blocks that are free once it's on disk, in new blocks. It's added last.
#[derive(Debug)]
pub(crate) struct TreeImage {
    version: u64,
    root: BlockId,
    pages: Vec<PageImage>,
    values: Vec<ValueImage>,

    /// The blocks that the tree holds and the checkpoint doesn't name.
    freed: Vec<BlockId>,

    /// The blocks of the map of the free blocks.
    map: Vec<BlockId>,

    /// The encoded map of the free blocks.
    map_bytes: Vec<u8>,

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
            freed: Vec::default(),
            map: Vec::default(),
            map_bytes: Vec::default(),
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

    /// Gets the blocks that the tree holds and the checkpoint doesn't name.
    ///
    /// # Note
    /// - An open of the checkpoint finds them free.
    pub(crate) fn freed(&self) -> &[BlockId] {
        &self.freed
    }

    /// Gets the first block of the map of the free blocks.
    ///
    /// # Panics
    /// - If the map wasn't added.
    pub(crate) fn map(&self) -> BlockId {
        self.map[0]
    }

    /// Gets the tree's clock when the pages were encoded.
    pub(crate) fn clock(&self) -> u64 {
        self.clock
    }

    /// Gets the number of blocks that the tree had retired when the pages were encoded.
    pub(crate) fn retired(&self) -> usize {
        self.retired
    }

    /// Gets the new blocks of the pages, the large values and the map.
    pub(crate) fn blocks(&self) -> Vec<BlockId> {
        let pages = self
            .pages
            .iter()
            .flat_map(|page| page.blocks.iter().copied());
        let values = self.values.iter().flat_map(|value| value.run.blocks());
        pages
            .chain(values)
            .chain(self.map.iter().copied())
            .collect()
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

    /// Adds the `blocks` that the tree holds and the checkpoint doesn't name.
    pub(crate) fn add_freed(&mut self, blocks: &[BlockId]) {
        self.freed.extend_from_slice(blocks);
    }

    /// Adds the `map` of the free blocks, in new blocks of the `alloc`.
    ///
    /// # Note
    /// - The `alloc` gets a number of blocks, and gives the first of that many free ones in a row.
    /// - The map's own blocks are free in it, since an open reads them from the header.
    pub(crate) fn add_map(&mut self, map: &FreeMap, alloc: impl FnOnce(u64) -> BlockId) {
        let bytes: Vec<u8> = map.encode();
        let count: u64 = BlockChain::blocks_for(bytes.len()) as u64;
        self.map = alloc(count).run(count);
        self.map_bytes = bytes;
    }
}

impl TreeImage {
    //! Conversion

    /// Converts the image into its pages, its large values and the blocks of its map.
    pub(crate) fn into_parts(self) -> (Vec<PageImage>, Vec<ValueImage>, Vec<BlockId>) {
        (self.pages, self.values, self.map)
    }
}

impl TreeImage {
    //! Write

    /// Writes the large values, the pages and the map to their blocks of the `file`, then syncs.
    ///
    /// # Panics
    /// - If the map wasn't added.
    pub(crate) async fn write(&self, file: &impl BlockFile) -> Result<(), Error> {
        self.write_pages(file).await?;
        BlockChain::write(file, &self.map, &self.map_bytes).await?;
        file.sync().await
    }

    /// Writes the large values and the pages to their blocks of the `file`, without a sync.
    ///
    /// # Note
    /// - It's for an early write of pages, which no checkpoint names yet.
    pub(crate) async fn write_pages(&self, file: &impl BlockFile) -> Result<(), Error> {
        for value in &self.values {
            value.run.write(file, &value.bytes).await?;
        }
        for page in &self.pages {
            BlockChain::write(file, &page.blocks, &page.bytes).await?;
        }
        Ok(())
    }
}
