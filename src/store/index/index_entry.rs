/// A committed value of an [Index](crate::Index).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct IndexEntry<'a> {
    /// The version of the commit that wrote the value.
    pub(crate) version: u64,

    pub(crate) value: &'a [u8],
}
