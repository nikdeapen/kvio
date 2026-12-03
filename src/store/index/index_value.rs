use std::convert::Infallible;

/// The value of an [IndexEntry](crate::IndexEntry): its bytes, or where it's stored in a file.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum IndexValue<'a, S> {
    /// The value's bytes.
    Bytes(&'a [u8]),

    /// Where the value is in the index's file, to read it from there.
    Stored(S),
}

impl<'a> IndexValue<'a, Infallible> {
    //! Properties

    /// Gets the bytes, which an index without a file always has.
    pub(crate) fn bytes(self) -> &'a [u8] {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Stored(never) => match never {},
        }
    }
}
