use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// A block file on the file system.
///
/// # Note
/// - Each read, write, and sync blocks the calling thread.
/// - The file is locked for this [StdFile] alone, until it is dropped.
#[derive(Debug)]
pub(crate) struct StdFile {
    file: File,
}

impl StdFile {
    //! Construction

    /// Creates the [StdFile] as a new file with no blocks.
    ///
    /// # Note
    /// - The file's name is durable once this returns.
    ///
    /// # Errors
    /// - An I/O error with `AlreadyExists` if there is a file at the `path`.
    pub(crate) fn create(path: &Path) -> Result<Self, Error> {
        let file: File = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        let created: Result<Self, Error> = Self::locked(file).and_then(|file| {
            Self::sync_dir(path)?;
            Ok(file)
        });
        if created.is_err() {
            let _ = std::fs::remove_file(path);
        }
        created
    }

    /// Opens the [StdFile] of the file at the `path`.
    ///
    /// # Errors
    /// - An I/O error with `NotFound` if there is no file at the `path`.
    /// - [Error::FileInUse] if another [StdFile] has the file.
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        let file: File = OpenOptions::new().read(true).write(true).open(path)?;
        Self::locked(file)
    }

    /// Creates the [StdFile] of an open `file`, and locks the file for it alone.
    ///
    /// # Errors
    /// - [Error::FileInUse] if another [StdFile] has the file.
    fn locked(file: File) -> Result<Self, Error> {
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(Error::FileInUse),
            Err(TryLockError::Error(error)) => Err(Error::from(error)),
        }
    }

    /// Makes the names in the directory of the `path` durable.
    fn sync_dir(path: &Path) -> Result<(), Error> {
        let dir: &Path = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}

impl BlockFile for StdFile {
    async fn blocks(&self) -> Result<u64, Error> {
        Ok(self.file.metadata()?.len() / BlockBuf::BLOCK_SIZE as u64)
    }

    async fn read(&self, first: BlockId, mut buffer: BlockBuf) -> Result<BlockBuf, Error> {
        self.file
            .read_exact_at(buffer.as_bytes_mut(), first.offset())?;
        Ok(buffer)
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        self.file.write_all_at(buffer.as_bytes(), first.offset())?;
        Ok(buffer)
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        self.file.set_len(end.offset())?;
        Ok(())
    }

    async fn sync(&self) -> Result<(), Error> {
        #[cfg(target_os = "macos")]
        self.file.sync_all()?;
        #[cfg(not(target_os = "macos"))]
        self.file.sync_data()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::TempPath;
    use crate::store::suite::block_on;
    use std::io::ErrorKind;

    /// Creates a buffer of the number of `blocks` with every byte set to the `byte`.
    fn filled(blocks: usize, byte: u8) -> BlockBuf {
        let mut buffer: BlockBuf = BlockBuf::new(blocks);
        buffer.as_bytes_mut().fill(byte);
        buffer
    }

    /// Reads the number of `blocks` from the `first` on.
    fn read(file: &StdFile, first: u64, blocks: usize) -> Result<BlockBuf, Error> {
        block_on(file.read(BlockId::new(first), BlockBuf::new(blocks)))
    }

    /// Gets the kind of the I/O `error`.
    fn kind(error: Error) -> Option<ErrorKind> {
        match error {
            Error::Io { kind, .. } => Some(kind),
            _ => None,
        }
    }

    #[test]
    fn write_then_read() {
        let path: TempPath = TempPath::new("write_then_read");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        block_on(file.write(BlockId::new(0), filled(1, 1))).unwrap();
        block_on(file.write(BlockId::new(2), filled(2, 3))).unwrap();
        block_on(file.sync()).unwrap();
        assert_eq!(block_on(file.blocks()), Ok(4));
        assert!(read(&file, 0, 1).unwrap().as_bytes() == filled(1, 1).as_bytes());
        assert!(read(&file, 1, 1).unwrap().as_bytes() == filled(1, 0).as_bytes());
        assert!(read(&file, 2, 2).unwrap().as_bytes() == filled(2, 3).as_bytes());
    }

    #[test]
    fn read_past_end() {
        let path: TempPath = TempPath::new("read_past_end");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        block_on(file.write(BlockId::new(0), filled(1, 1))).unwrap();
        let past: Error = read(&file, 0, 2).unwrap_err();
        assert_eq!(kind(past), Some(ErrorKind::UnexpectedEof));
    }

    #[test]
    fn blocks_are_whole() {
        let path: TempPath = TempPath::new("blocks_are_whole");
        std::fs::write(path.path(), [7; BlockBuf::BLOCK_SIZE * 3 / 2]).unwrap();
        let file: StdFile = StdFile::open(path.path()).unwrap();
        assert_eq!(block_on(file.blocks()), Ok(1));
    }

    #[test]
    fn truncate() {
        let path: TempPath = TempPath::new("truncate");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        block_on(file.write(BlockId::new(0), filled(3, 1))).unwrap();
        assert_eq!(block_on(file.truncate(BlockId::new(1))), Ok(()));
        assert_eq!(block_on(file.blocks()), Ok(1));
        let past: Error = read(&file, 1, 1).unwrap_err();
        assert_eq!(kind(past), Some(ErrorKind::UnexpectedEof));
    }

    #[test]
    fn open_a_missing_file() {
        let path: TempPath = TempPath::new("open_a_missing_file");
        let missing: Error = StdFile::open(path.path()).unwrap_err();
        assert_eq!(kind(missing), Some(ErrorKind::NotFound));
    }

    #[test]
    fn open_a_file_in_use() {
        let path: TempPath = TempPath::new("open_a_file_in_use");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        assert_eq!(StdFile::open(path.path()).unwrap_err(), Error::FileInUse);
        drop(file);
        let file: StdFile = StdFile::open(path.path()).unwrap();
        assert_eq!(StdFile::open(path.path()).unwrap_err(), Error::FileInUse);
        drop(file);
    }

    #[test]
    fn create_over_a_file() {
        let path: TempPath = TempPath::new("create_over_a_file");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        let again: Error = StdFile::create(path.path()).unwrap_err();
        assert_eq!(kind(again), Some(ErrorKind::AlreadyExists));
        drop(file);
    }
}
