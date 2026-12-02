use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId};

/// The first block of a store's file, which marks the file as a store.
///
/// # Note
/// - It holds the mark, then the version of the file's format. The rest of the block is zero.
pub(crate) struct FileHeader;

impl FileHeader {
    //! Constants

    /// The block after the header.
    pub(crate) const END: u64 = 1;

    /// The mark at the start of the file.
    const MARK: [u8; 4] = *b"kvio";

    /// The version of the file's format.
    const VERSION: u32 = 1;
}

impl FileHeader {
    //! Write

    /// Writes the header to the `file`, and syncs it.
    pub(crate) async fn write(file: &impl BlockFile) -> Result<(), Error> {
        file.write(BlockId::new(0), Self::block()).await?;
        file.sync().await
    }

    /// Makes the header's block.
    fn block() -> BlockBuf {
        let mut block: BlockBuf = BlockBuf::new(1);
        let bytes: &mut [u8] = block.as_bytes_mut();
        bytes[..4].copy_from_slice(&Self::MARK);
        bytes[4..8].copy_from_slice(&Self::VERSION.to_le_bytes());
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block() {
        let block: BlockBuf = FileHeader::block();
        let bytes: &[u8] = block.as_bytes();
        assert_eq!(&bytes[..8], b"kvio\x01\0\0\0");
        assert!(bytes[8..].iter().all(|byte| *byte == 0));
    }
}
