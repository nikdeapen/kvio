use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId};

/// The first block of a store's file, which marks the file as a store of its format.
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
    //! Read & Write

    /// Writes the header to the `file`, and syncs it.
    pub(crate) async fn write(file: &impl BlockFile) -> Result<(), Error> {
        file.write(BlockId::new(0), Self::block()).await?;
        file.sync().await
    }

    /// Checks that the `file` starts with the header.
    ///
    /// # Errors
    /// - [Error::UnknownFormat] if it doesn't.
    pub(crate) async fn check(file: &impl BlockFile) -> Result<(), Error> {
        if file.blocks().await? < Self::END {
            return Err(Error::UnknownFormat);
        }
        let block: BlockBuf = file.read(BlockId::new(0), BlockBuf::new(1)).await?;
        if block.as_bytes() == Self::block().as_bytes() {
            Ok(())
        } else {
            Err(Error::UnknownFormat)
        }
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
    use crate::disk::{StdFile, TempPath};
    use crate::store::suite::block_on;

    /// Checks the header of a file with the `bytes`.
    fn check(bytes: &[u8]) -> Result<(), Error> {
        let path: TempPath = TempPath::new("check");
        std::fs::write(path.path(), bytes).unwrap();
        let file: StdFile = StdFile::open(path.path()).unwrap();
        block_on(FileHeader::check(&file))
    }

    #[test]
    fn check_cases() {
        let header: Vec<u8> = FileHeader::block().as_bytes().to_vec();
        let with = |at: usize, byte: u8| -> Vec<u8> {
            let mut bytes: Vec<u8> = header.clone();
            bytes[at] = byte;
            bytes
        };
        let test_cases: &[(&str, Vec<u8>, Result<(), Error>)] = &[
            ("header", header.clone(), Ok(())),
            (
                "header then a log",
                [header.clone(), vec![1; 9000]].concat(),
                Ok(()),
            ),
            ("empty", Vec::default(), Err(Error::UnknownFormat)),
            ("short", header[..100].to_vec(), Err(Error::UnknownFormat)),
            ("zeros", vec![0; 4096], Err(Error::UnknownFormat)),
            ("mark", with(0, b'K'), Err(Error::UnknownFormat)),
            ("version", with(4, 2), Err(Error::UnknownFormat)),
            ("rest", with(100, 1), Err(Error::UnknownFormat)),
        ];
        for (name, bytes, expected) in test_cases {
            assert_eq!(check(bytes), *expected, "case: {name}");
        }
    }

    #[test]
    fn block() {
        let block: BlockBuf = FileHeader::block();
        let bytes: &[u8] = block.as_bytes();
        assert_eq!(&bytes[..8], b"kvio\x01\0\0\0");
        assert!(bytes[8..].iter().all(|byte| *byte == 0));
    }
}
