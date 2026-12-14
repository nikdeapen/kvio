use crate::Error;
use crate::disk::BlockBuf;

/// The options of a [DiskStore](crate::disk::DiskStore).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct DiskOptions {
    /// The number of bytes of pages that the store keeps in memory.
    ///
    /// # Note
    /// - A page counts for its encoded length, and the bytes of its large values in memory.
    /// - Each page right below a page in memory counts for some bytes too, even if it isn't read.
    /// - Past it, pages that are as their copy in the file are dropped, those used long ago first.
    /// - Past it, changed pages are written to the file before the next checkpoint, then dropped.
    /// - A page stays while a page below it is in memory.
    /// - A read or commit keeps the pages it uses while it loads missing ones, even past it.
    /// - Must be at least [DiskOptions::MIN_CACHE_BYTES].
    pub cache_bytes: usize,

    /// The number of bytes of log that the store's automatic checkpoints wait for.
    ///
    /// # Note
    /// - [DiskStore::run_checkpoints](crate::disk::DiskStore::run_checkpoints) writes them.
    /// - It writes one once the log after the latest checkpoint is this long.
    /// - The log's length is its blocks in the file, and its records that are yet to be written.
    /// - Must be at least [DiskOptions::MIN_CHECKPOINT_LOG_BYTES].
    pub checkpoint_log_bytes: u64,

    /// Whether large values are compressed with LZ4 in their runs of blocks.
    ///
    /// # Note
    /// - A value is compressed only if that saves at least a block. Values in leaves never are.
    /// - Needs the `lz4` feature. A store reads compressed values only with it.
    /// - It's `false` by default.
    pub compress_values: bool,
}

impl DiskOptions {
    //! Constants

    /// The fewest bytes of pages that a store can keep in memory.
    pub const MIN_CACHE_BYTES: usize = BlockBuf::BLOCK_SIZE;

    /// The fewest bytes of log that automatic checkpoints can wait for.
    pub const MIN_CHECKPOINT_LOG_BYTES: u64 = BlockBuf::BLOCK_SIZE as u64;

    /// The number of bytes of pages that a store keeps in memory by default.
    pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

    /// The number of bytes of log that a store's automatic checkpoints wait for by default.
    pub const DEFAULT_CHECKPOINT_LOG_BYTES: u64 = 64 * 1024 * 1024;

    /// Options with a small cache, so a store drops its pages and writes them early.
    #[cfg(test)]
    pub(crate) const SMALL_CACHE: Self = Self {
        cache_bytes: 8 * 1024,
        checkpoint_log_bytes: Self::DEFAULT_CHECKPOINT_LOG_BYTES,
        compress_values: false,
    };
}

impl DiskOptions {
    //! Validation

    /// Checks that the options are within valid bounds.
    ///
    /// # Errors
    /// - [Error::InvalidOptions] if any option is below its minimum.
    /// - [Error::InvalidOptions] if values are to be compressed without the `lz4` feature.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.cache_bytes < Self::MIN_CACHE_BYTES
            || self.checkpoint_log_bytes < Self::MIN_CHECKPOINT_LOG_BYTES
            || (self.compress_values && !cfg!(feature = "lz4"))
        {
            return Err(Error::InvalidOptions);
        }
        Ok(())
    }
}

impl Default for DiskOptions {
    fn default() -> Self {
        Self {
            cache_bytes: Self::DEFAULT_CACHE_BYTES,
            checkpoint_log_bytes: Self::DEFAULT_CHECKPOINT_LOG_BYTES,
            compress_values: false,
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

    #[test]
    fn validate_bounds() {
        let valid: DiskOptions = DiskOptions {
            cache_bytes: DiskOptions::MIN_CACHE_BYTES,
            checkpoint_log_bytes: DiskOptions::MIN_CHECKPOINT_LOG_BYTES,
            compress_values: false,
        };
        assert_eq!(valid.validate(), Ok(()));
        assert_eq!(DiskOptions::default().validate(), Ok(()));

        let invalid: [DiskOptions; 4] = [
            DiskOptions {
                cache_bytes: 0,
                ..valid
            },
            DiskOptions {
                cache_bytes: DiskOptions::MIN_CACHE_BYTES - 1,
                ..valid
            },
            DiskOptions {
                checkpoint_log_bytes: 0,
                ..valid
            },
            DiskOptions {
                checkpoint_log_bytes: DiskOptions::MIN_CHECKPOINT_LOG_BYTES - 1,
                ..valid
            },
        ];
        for options in invalid {
            assert_eq!(options.validate(), Err(Error::InvalidOptions));
        }
    }

    #[test]
    fn compressed_values_need_the_lz4_feature() {
        let compressed: DiskOptions = DiskOptions {
            compress_values: true,
            ..DiskOptions::default()
        };
        let expected: Result<(), Error> = match cfg!(feature = "lz4") {
            true => Ok(()),
            false => Err(Error::InvalidOptions),
        };
        assert_eq!(compressed.validate(), expected);
    }
}
