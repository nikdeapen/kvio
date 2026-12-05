use crate::Error;
use crate::disk::{BlockChain, BlockFile, BlockId, MapParts};

/// What a checkpoint writes of the map of the free blocks of its file. See [FreeMap].
///
/// # Note
/// - It's the last part of the map, which is a new base or the changes since the part before it.
///
/// [FreeMap]: crate::disk::FreeMap
#[derive(Debug, Default)]
pub(crate) struct MapImage {
    /// Where the map is, with its new part.
    parts: MapParts,

    /// The encoded new part.
    bytes: Vec<u8>,
}

impl MapImage {
    //! Construction

    /// Creates the [MapImage] of the map in the `parts`, whose last part has the `bytes`.
    pub(crate) fn new(parts: MapParts, bytes: Vec<u8>) -> Self {
        Self { parts, bytes }
    }
}

impl MapImage {
    //! Properties

    /// Gets where the map is, with its new part.
    #[cfg(test)]
    pub(crate) fn parts(&self) -> &MapParts {
        &self.parts
    }

    /// Gets the first block of the new part.
    ///
    /// # Panics
    /// - If the image is of no map.
    pub(crate) fn first(&self) -> BlockId {
        self.blocks()[0]
    }

    /// Gets the blocks of the new part.
    pub(crate) fn blocks(&self) -> &[BlockId] {
        self.parts.last_blocks()
    }
}

impl MapImage {
    //! Write

    /// Writes the new part to its blocks of the `file`, without a sync.
    ///
    /// # Panics
    /// - If the image is of no map.
    pub(crate) async fn write(&self, file: &impl BlockFile) -> Result<(), Error> {
        BlockChain::write(file, self.blocks(), &self.bytes).await
    }
}
