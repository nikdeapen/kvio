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
        let file: Self = Self::locked(file)?;
        Self::sync_dir(path)?;
        Ok(file)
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
    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        self.file.write_all_at(buffer.as_bytes(), first.offset())?;
        Ok(buffer)
    }

    async fn sync(&self) -> Result<(), Error> {
        self.file.sync_data()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::TempPath;
    use std::io::ErrorKind;

    #[test]
    fn create_over_a_file() {
        let path: TempPath = TempPath::new("create_over_a_file");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        let again: Error = StdFile::create(path.path()).unwrap_err();
        assert!(matches!(
            again,
            Error::Io {
                kind: ErrorKind::AlreadyExists,
                ..
            }
        ));
        drop(file);
    }
}
