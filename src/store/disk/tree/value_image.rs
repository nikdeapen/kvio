use crate::disk::ValueRun;

/// A large value of a [TreeImage](crate::disk::TreeImage), for its new run of blocks.
#[derive(Debug)]
pub(crate) struct ValueImage {
    /// The key of the value.
    pub(crate) key: Vec<u8>,

    /// The version of the key that the value is from.
    pub(crate) version: u64,

    /// The new run of the value.
    pub(crate) run: ValueRun,

    /// The bytes of the run, which are the value, or it compressed.
    pub(crate) bytes: Vec<u8>,
}
