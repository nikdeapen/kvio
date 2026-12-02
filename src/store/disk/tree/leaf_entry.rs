use crate::IndexEntry;

/// An entry of a [LeafPage](crate::disk::LeafPage).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct LeafEntry {
    pub(crate) key: Vec<u8>,

    /// The version of the commit that wrote the value.
    pub(crate) version: u64,

    pub(crate) value: Vec<u8>,
}

impl LeafEntry {
    //! Constants

    /// The bytes of an encoded entry besides its key and value: their lengths, and the version.
    pub(crate) const OVERHEAD: usize = 16;
}

impl LeafEntry {
    //! Properties

    /// Gets the length of the encoded entry.
    pub(crate) fn encoded_len(&self) -> usize {
        Self::OVERHEAD + self.key.len() + self.value.len()
    }

    /// Gets the entry as an [IndexEntry].
    pub(crate) fn to_index_entry(&self) -> IndexEntry<'_> {
        IndexEntry {
            version: self.version,
            value: &self.value,
        }
    }
}
