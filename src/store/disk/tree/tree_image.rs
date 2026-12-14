use crate::Error;
use crate::disk::{
    BlockChain, BlockFile, BlockId, BlockRuns, MapImage, Page, PageId, PageImage, ValueImage,
    ValueRun,
};
use std::borrow::Cow;
use std::sync::Arc;

/// A node in an [ImagePlan] captured under the tree's read lock.
#[derive(Debug)]
pub(crate) enum PlanNode {
    /// An unchanged page whose first block on disk stays as it is.
    Unchanged(BlockId),

    /// A changed page whose [Page] handle was cloned for off-lock encoding.
    Changed {
        id: PageId,
        page: Arc<Page>,
        old_blocks: Vec<BlockId>,
        children: Vec<PlanNode>,
    },
}

/// A snapshot of changed pages captured under the tree's read lock, ready to encode off-lock.
///
/// # Note
/// - Capturing only clones `Arc<Page>` handles, so commits do not wait for page encoding or block
///   allocation.
#[derive(Debug)]
pub(crate) struct ImagePlan {
    version: u64,
    clock: u64,
    retired: Vec<BlockId>,
    root: PlanNode,
    compress: bool,
}

/// A snapshot of pages for an early write, ready to encode off-lock.
#[derive(Debug)]
pub(crate) struct EarlyPlan {
    version: u64,
    clock: u64,
    nodes: Vec<PlanNode>,
    compress: bool,
}

impl ImagePlan {
    //! Construction & Encoding

    /// Creates an [ImagePlan] captured at the `version`, `clock`, `retired` blocks, and `root`.
    ///
    /// # Note
    /// - Its large values are compressed if `compress` is set. See [ValueRun::bytes_of].
    pub(crate) fn new(
        version: u64,
        clock: u64,
        retired: Vec<BlockId>,
        root: PlanNode,
        compress: bool,
    ) -> Self {
        Self {
            version,
            clock,
            retired,
            root,
            compress,
        }
    }

    /// Gets the version that this plan captures.
    pub(crate) fn version(&self) -> u64 {
        self.version
    }

    /// Encodes all changed pages and large values into new blocks from `alloc`.
    pub(crate) fn encode(self, mut alloc: impl FnMut(u64) -> BlockId) -> TreeImage {
        let mut image: TreeImage = TreeImage::new(self.version, self.clock, self.retired.len());
        image.add_freed(&self.retired);
        let root: BlockId = encode_node(self.root, self.compress, &mut alloc, &mut image);
        image.set_root(root);
        image
    }
}

impl EarlyPlan {
    //! Construction & Encoding

    /// Creates an [EarlyPlan] captured at the `version`, `clock`, and `nodes`.
    ///
    /// # Note
    /// - Its large values are compressed if `compress` is set. See [ValueRun::bytes_of].
    pub(crate) fn new(version: u64, clock: u64, nodes: Vec<PlanNode>, compress: bool) -> Self {
        Self {
            version,
            clock,
            nodes,
            compress,
        }
    }

    /// Encodes all planned early-write pages and large values into new blocks from `alloc`.
    pub(crate) fn encode(self, mut alloc: impl FnMut(u64) -> BlockId) -> TreeImage {
        let mut image: TreeImage = TreeImage::new(self.version, self.clock, 0);
        for node in self.nodes {
            let _: BlockId = encode_node(node, self.compress, &mut alloc, &mut image);
        }
        image
    }
}

/// Encodes a [PlanNode] and its changed children into `image`, allocating blocks with `alloc`.
///
/// # Note
/// - Its large values are compressed if `compress` is set. See [ValueRun::bytes_of].
fn encode_node(
    node: PlanNode,
    compress: bool,
    alloc: &mut impl FnMut(u64) -> BlockId,
    image: &mut TreeImage,
) -> BlockId {
    match node {
        PlanNode::Unchanged(first) => first,
        PlanNode::Changed {
            id,
            page,
            old_blocks,
            children,
        } => {
            let children: Vec<BlockId> = children
                .into_iter()
                .map(|child| encode_node(child, compress, alloc, image))
                .collect();
            let bytes: Vec<u8> = page.encode(&children, &mut |key, version, value| {
                let (bytes, is_compressed): (Cow<'_, [u8]>, bool) =
                    ValueRun::bytes_of(value, compress);
                let first: BlockId = alloc(ValueRun::blocks_for(bytes.len() as u64));
                let run: ValueRun = ValueRun::of_bytes(first, &bytes, is_compressed);
                image.add_value(ValueImage {
                    key: key.to_vec(),
                    version,
                    run,
                    bytes: bytes.into_owned(),
                });
                run
            });
            let count: u64 = BlockChain::blocks_for(bytes.len()) as u64;
            let first: BlockId = alloc(count);
            let blocks: Vec<BlockId> = first.run(count);
            image.add_freed(&old_blocks);
            image.add_page(PageImage { id, blocks, bytes });
            first
        }
    }
}

/// What a checkpoint of a [Tree](crate::disk::Tree) writes.
///
/// # Note
/// - It's of the tree as of a version.
/// - Its pages are the ones that changed since they were saved, each in new blocks.
/// - An inner page names the new blocks of its children that changed, and the old ones of the rest.
/// - Its values are the large values of its pages that no checkpoint wrote, each in a new run.
/// - Its map is of the blocks that are free once it's on disk. It's added last.
#[derive(Debug)]
pub(crate) struct TreeImage {
    version: u64,
    root: BlockId,
    pages: Vec<PageImage>,
    values: Vec<ValueImage>,

    /// The blocks that the tree holds and the checkpoint doesn't name.
    freed: Vec<BlockId>,

    /// The image of the map of the free blocks.
    map: MapImage,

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
            map: MapImage::default(),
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

    /// Gets the first block of the last part of the map of the free blocks.
    ///
    /// # Panics
    /// - If the map wasn't added.
    pub(crate) fn map(&self) -> BlockId {
        self.map.first()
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
        let map = self.map.blocks().iter().copied();
        pages.chain(values).chain(map).collect()
    }

    /// Checks whether any retired block overlaps a newly allocated block of this image.
    pub(crate) fn has_block_conflict(&self) -> bool {
        if self.freed.is_empty() {
            return false;
        }
        let mut allocated: BlockRuns = BlockRuns::default();
        for page in &self.pages {
            for block in &page.blocks {
                allocated.add(block.index()..block.index() + 1);
            }
        }
        for value in &self.values {
            let start: u64 = value.run.first().index();
            allocated.add(start..start + ValueRun::blocks_for(value.run.len()));
        }
        self.freed
            .iter()
            .any(|block| allocated.is_overlapping(&(block.index()..block.index() + 1)))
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

    /// Adds the image of the `map` of the free blocks.
    pub(crate) fn add_map(&mut self, map: MapImage) {
        self.map = map;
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

    /// Writes the large values, the pages and the map to their blocks of the `file`, then syncs.
    ///
    /// # Panics
    /// - If the map wasn't added.
    pub(crate) async fn write(&self, file: &impl BlockFile) -> Result<(), Error> {
        self.write_pages(file).await?;
        self.map.write(file).await?;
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
