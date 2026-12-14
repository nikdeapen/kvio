use crate::Error;
use crate::disk::{
    BlockBuf, BlockFile, BlockId, CreateFuture, FileOp, InFlight, IoFuture, IoJob, IoPool, IoSlot,
};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A block file on the file system backed by a background I/O pool.
///
/// # Note
/// - Each async read, write, truncate and sync runs on the [IoPool], so no executor thread blocks.
/// - A sync waits for every write submitted before it, including dropped ones.
/// - The file is locked for this [StdFile] alone, until it is dropped.
#[derive(Debug)]
pub(crate) struct StdFile {
    file: Arc<File>,
    in_flight: Arc<InFlight>,
}

impl Drop for StdFile {
    fn drop(&mut self) {
        self.in_flight.wait_all();
        let _ = self.file.unlock();
    }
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

    /// Creates the [StdFile] on the background I/O pool without blocking the executor thread.
    pub(crate) async fn create_async(path: PathBuf) -> Result<Self, Error> {
        CreateFuture::new(IoPool::global(), path).await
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

    /// Opens the [StdFile] on the background I/O pool without blocking the executor thread.
    pub(crate) async fn open_async(path: PathBuf) -> Result<Self, Error> {
        let slot: Arc<IoSlot<Result<Self, Error>>> = IoSlot::new();
        let job: IoJob = IoJob::Open {
            path,
            slot: slot.clone(),
        };
        Self::run(job, slot).await
    }

    /// Waits asynchronously until all in-flight operations on this file complete.
    pub(crate) async fn drain(&self) {
        self.in_flight.drain().await;
    }

    /// Creates the [StdFile] of an open `file`, and locks the file for it alone.
    ///
    /// # Note
    /// - On Windows the lock is mandatory, so another handle can't read or write the file.
    ///
    /// # Errors
    /// - [Error::FileInUse] if another [StdFile] has the file.
    fn locked(file: File) -> Result<Self, Error> {
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file: Arc::new(file),
                in_flight: Arc::default(),
            }),
            Err(TryLockError::WouldBlock) => Err(Error::FileInUse),
            Err(TryLockError::Error(error)) => Err(Error::from(error)),
        }
    }

    /// Makes the names in the directory of the `path` durable.
    ///
    /// # Note
    /// - On Windows it does nothing, since a directory can't be opened to sync there.
    #[cfg(not(windows))]
    fn sync_dir(path: &Path) -> Result<(), Error> {
        let dir: &Path = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// Makes the names in the directory of the `path` durable.
    ///
    /// # Note
    /// - On Windows it does nothing, since a directory can't be opened to sync there.
    #[cfg(windows)]
    fn sync_dir(_path: &Path) -> Result<(), Error> {
        Ok(())
    }
}

impl StdFile {
    //! Operations

    /// Reads the whole `buffer` from the `file` at the `offset`.
    ///
    /// # Note
    /// - On Windows it moves the file's cursor, which no other code uses.
    pub(crate) fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset);
        #[cfg(windows)]
        return Self::seek_read_all(file, buffer, offset);
    }

    /// Writes the whole `buffer` to the `file` at the `offset`.
    ///
    /// # Note
    /// - On Windows it moves the file's cursor, which no other code uses.
    pub(crate) fn write_at(file: &File, buffer: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::write_all_at(file, buffer, offset);
        #[cfg(windows)]
        return Self::seek_write_all(file, buffer, offset);
    }

    /// Reads the whole `buffer` from the `file` at the `offset`, a part at a time.
    #[cfg(windows)]
    fn seek_read_all(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;

        while !buffer.is_empty() {
            match file.seek_read(buffer, offset) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                Ok(read) => {
                    buffer = &mut buffer[read..];
                    offset += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Writes the whole `buffer` to the `file` at the `offset`, a part at a time.
    #[cfg(windows)]
    fn seek_write_all(file: &File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;

        while !buffer.is_empty() {
            match file.seek_write(buffer, offset) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(written) => {
                    buffer = &buffer[written..];
                    offset += written as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Makes the data of the `file` durable.
    ///
    /// # Note
    /// - On macOS it syncs all of the file, since its data sync isn't always durable.
    pub(crate) fn sync_data(file: &File) -> Result<(), Error> {
        #[cfg(target_os = "macos")]
        file.sync_all()?;
        #[cfg(not(target_os = "macos"))]
        file.sync_data()?;
        Ok(())
    }

    /// Starts an operation of the file, which isn't a write or a truncate.
    fn start_op(&self) -> FileOp {
        FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.start_op(),
        }
    }

    /// Runs the `job`, and gets the result it sets in the `slot`.
    ///
    /// # Note
    /// - On Linux with the `io-uring` feature, the reads, writes and syncs go to the [IoRings].
    /// - Other jobs, and each job if the kernel refuses io_uring, go to the [IoPool].
    fn run<T>(job: IoJob, slot: Arc<IoSlot<T>>) -> IoFuture<T> {
        #[cfg(all(target_os = "linux", feature = "io-uring"))]
        let job: IoJob = match crate::disk::IoRings::global() {
            Some(rings) => match rings.submit(job) {
                Ok(()) => return IoFuture::new(slot),
                Err(job) => job,
            },
            None => job,
        };
        IoPool::global().push(job);
        IoFuture::new(slot)
    }
}

impl StdFile {
    //! Tests

    /// Reads the whole file through its own handle, since another handle can't on Windows.
    #[cfg(test)]
    pub(crate) fn contents(&self) -> Vec<u8> {
        let len: u64 = self.file.metadata().unwrap().len();
        let mut contents: Vec<u8> = vec![0; len as usize];
        Self::read_at(&self.file, &mut contents, 0).unwrap();
        contents
    }
}

impl BlockFile for StdFile {
    async fn blocks(&self) -> Result<u64, Error> {
        let slot: Arc<IoSlot<Result<u64, Error>>> = IoSlot::new();
        let job: IoJob = IoJob::Blocks {
            op: self.start_op(),
            slot: slot.clone(),
        };
        Self::run(job, slot).await
    }

    async fn read(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let slot: Arc<IoSlot<Result<BlockBuf, Error>>> = IoSlot::new();
        let job: IoJob = IoJob::Read {
            op: self.start_op(),
            first,
            buffer,
            slot: slot.clone(),
        };
        Self::run(job, slot).await
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.begin_write().await,
        };
        let slot: Arc<IoSlot<Result<BlockBuf, Error>>> = IoSlot::new();
        let job: IoJob = IoJob::Write {
            op,
            first,
            buffer,
            slot: slot.clone(),
        };
        Self::run(job, slot).await
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.begin_truncate().await,
        };
        let slot: Arc<IoSlot<Result<(), Error>>> = IoSlot::new();
        let job: IoJob = IoJob::Truncate {
            op,
            end,
            slot: slot.clone(),
        };
        Self::run(job, slot).await
    }

    async fn sync(&self) -> Result<(), Error> {
        let barrier: u64 = self.in_flight.write_barrier();
        self.in_flight.wait_writes_before(barrier).await;
        let slot: Arc<IoSlot<Result<(), Error>>> = IoSlot::new();
        let job: IoJob = IoJob::Sync {
            op: self.start_op(),
            slot: slot.clone(),
        };
        Self::run(job, slot).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::TempPath;
    use crate::store::suite::block_on;
    use std::io::ErrorKind;
    use std::pin::pin;
    use std::task::{Context, Waker};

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

    #[test]
    fn sync_waits_for_dropped_write() {
        let path: TempPath = TempPath::new("sync_waits_for_dropped_write");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        {
            let mut write = pin!(file.write(BlockId::new(0), filled(1, 9)));
            let mut context: Context = Context::from_waker(Waker::noop());
            let _ = write.as_mut().poll(&mut context);
        }
        block_on(file.sync()).unwrap();
        assert_eq!(
            read(&file, 0, 1).unwrap().as_bytes(),
            filled(1, 9).as_bytes()
        );
    }

    #[test]
    fn drop_unlocks_shared_open_file_description() {
        let path: TempPath = TempPath::new("drop_unlocks_shared_open_file_description");
        let file: StdFile = StdFile::create(path.path()).unwrap();
        // A duplicated descriptor models a child process between fork and exec.
        let inherited: File = file.file.try_clone().unwrap();
        drop(file);
        assert!(StdFile::open(path.path()).is_ok());
        drop(inherited);
    }
}
