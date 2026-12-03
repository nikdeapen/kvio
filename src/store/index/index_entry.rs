use crate::IndexValue;

/// A committed value of an [Index](crate::Index).
///
/// # Note
/// - A value that the index keeps in its file is read from there. `S` is where it's stored.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct IndexEntry<'a, S> {
    /// The version of the commit that wrote the value.
    pub(crate) version: u64,

    pub(crate) value: IndexValue<'a, S>,
}
