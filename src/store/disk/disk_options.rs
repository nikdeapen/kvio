/// The options of a [DiskStore](crate::disk::DiskStore).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct DiskOptions {
    /// The number of bytes of pages that the store keeps in memory.
    ///
    /// # Note
    /// - A page counts for its encoded length, and the bytes of its large values in memory.
    /// - Each page right below a page in memory counts for some bytes too, even if it isn't read.
    /// - Past it, pages that are as their copy in the file are dropped, least recently used first.
    /// - Past it, changed pages are written to the file before the next checkpoint, then dropped.
    /// - A page stays while a page below it is in memory.
    /// - A read or commit keeps the pages it uses while it loads missing ones, even past it.
    pub cache_bytes: usize,

    /// The number of bytes of log that the store's automatic checkpoints wait for.
    ///
    /// # Note
    /// - [DiskStore::run_checkpoints](crate::disk::DiskStore::run_checkpoints) writes them.
    /// - It writes one once the log after the latest checkpoint is this long.
    /// - The log's length is its blocks in the file, and its records that are yet to be written.
    pub checkpoint_log_bytes: u64,
}

impl DiskOptions {
    //! Constants

    /// The number of bytes of pages that a store keeps in memory by default.
    pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

    /// The number of bytes of log that a store's automatic checkpoints wait for by default.
    pub const DEFAULT_CHECKPOINT_LOG_BYTES: u64 = 64 * 1024 * 1024;

    /// Options with a small cache, so a store drops its pages and writes them early.
    #[cfg(test)]
    pub(crate) const SMALL_CACHE: Self = Self {
        cache_bytes: 8 * 1024,
        checkpoint_log_bytes: Self::DEFAULT_CHECKPOINT_LOG_BYTES,
    };

    /// Options with a small cache that still holds a page of each level, with its children's slots.
    #[cfg(test)]
    pub(crate) const PATH_CACHE: Self = Self {
        cache_bytes: 4 * Self::SMALL_CACHE.cache_bytes,
        checkpoint_log_bytes: Self::DEFAULT_CHECKPOINT_LOG_BYTES,
    };
}

impl Default for DiskOptions {
    fn default() -> Self {
        Self {
            cache_bytes: Self::DEFAULT_CACHE_BYTES,
            checkpoint_log_bytes: Self::DEFAULT_CHECKPOINT_LOG_BYTES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_keeps_64_mib() {
        assert_eq!(DiskOptions::default().cache_bytes, 64 << 20);
    }

    #[test]
    fn default_checkpoints_at_64_mib_of_log() {
        assert_eq!(DiskOptions::default().checkpoint_log_bytes, 64 << 20);
    }
}
