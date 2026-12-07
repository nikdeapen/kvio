use crate::disk::{MapBase, MapImage};

/// The start of an image of a map of the free blocks.
#[derive(Debug)]
pub(crate) enum MapStart {
    /// The image of a part after the saved map, which is done.
    Part(MapImage),

    /// A new base, which is yet to be encoded.
    Base(MapBase),
}
