/// The options of a [DiskStore](crate::disk::DiskStore).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct DiskOptions {
    /// The number of bytes of pages that the store keeps in memory.
    ///
    /// # Note
    /// - A page counts for its encoded length, and the bytes of its large values in memory.
    /// - Past it, pages that are as their copy in the file are dropped, least recently used first.
    /// - Past it, changed pages are written to the file before the next checkpoint, then dropped.
    /// - A page stays while a page below it is in memory.
    /// - A read or commit keeps the pages it uses while it loads missing ones, even past it.
    pub cache_bytes: usize,
}

impl DiskOptions {
    //! Constants

    /// The number of bytes of pages that a store keeps in memory by default.
    pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

    /// Options with a small cache, so a store drops its pages and writes them early.
    #[cfg(test)]
    pub(crate) const SMALL_CACHE: Self = Self {
        cache_bytes: 8 * 1024,
    };
}

impl Default for DiskOptions {
    fn default() -> Self {
        Self {
            cache_bytes: Self::DEFAULT_CACHE_BYTES,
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
}
