/// Runtime statistics for a [DiskStore](crate::disk::DiskStore).
#[must_use]
#[non_exhaustive]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct DiskStats {
    /// The sequence number of the last commit.
    pub sequence: u64,

    /// The sequence number of the last commit durable in the log or a checkpoint.
    pub durable_sequence: u64,

    /// The sequence number of the latest checkpoint.
    pub checkpoint_sequence: u64,

    /// The bytes of the file currently spanned by the block allocator.
    pub file_bytes: u64,

    /// The free bytes available for reuse within the file.
    pub free_bytes: u64,

    /// The bytes of log accumulated since the latest checkpoint.
    pub log_bytes: u64,

    /// The bytes of pages currently counted in the memory cache.
    pub cache_bytes: usize,
}
