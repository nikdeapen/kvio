use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId};
use std::collections::{BTreeSet, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::future::poll_fn;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::thread;

/// One background I/O task.
type Job = Box<dyn FnOnce() + Send>;

/// Shared work queue for [IoPool].
type JobQueue = Arc<(Mutex<VecDeque<Job>>, Condvar)>;

/// Shared background thread pool for non-blocking [StdFile] syscalls.
struct IoPool {
    queue: JobQueue,
}

/// Shared completion slot between an [IoPool] worker and its awaiting [IoFuture].
struct IoSlot<T> {
    state: Mutex<IoSlotState<T>>,
}

/// State inside an [IoSlot].
struct IoSlotState<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

/// Future resolving to the result of a job submitted to [IoPool].
struct IoFuture<T> {
    slot: Arc<IoSlot<T>>,
}

impl<T> Future for IoFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let mut state = self.slot.state.lock().expect("io slot lock poisoned");
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl IoPool {
    //! Pool

    /// Minimum number of background I/O worker threads.
    const MIN_WORKERS: usize = 4;

    /// Maximum number of background I/O worker threads.
    const MAX_WORKERS: usize = 8;

    /// Gets the process-wide I/O pool, starting its worker threads on first use.
    fn global() -> &'static Self {
        static POOL: OnceLock<IoPool> = OnceLock::new();
        POOL.get_or_init(Self::new)
    }

    /// Starts the background I/O worker threads.
    fn new() -> Self {
        let workers: usize = thread::available_parallelism().map_or(Self::MIN_WORKERS, |count| {
            count.get().clamp(Self::MIN_WORKERS, Self::MAX_WORKERS)
        });
        let queue: JobQueue = Arc::default();
        for index in 0..workers {
            let queue: JobQueue = queue.clone();
            let _ = thread::Builder::new()
                .name(format!("kvio-io-{index}"))
                .spawn(move || Self::worker(queue));
        }
        Self { queue }
    }

    /// Runs queued I/O jobs until the process exits.
    fn worker(queue: JobQueue) {
        loop {
            let job: Job = {
                let mut pending = queue.0.lock().expect("io pool lock poisoned");
                while pending.is_empty() {
                    pending = queue.1.wait(pending).expect("io pool lock poisoned");
                }
                pending.pop_front().expect("checked non-empty")
            };
            job();
        }
    }

    /// Submits `work` to the pool and returns a future that resolves when it finishes.
    fn spawn<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> IoFuture<T> {
        let slot: Arc<IoSlot<T>> = Arc::new(IoSlot {
            state: Mutex::new(IoSlotState {
                result: None,
                waker: None,
            }),
        });
        let worker_slot: Arc<IoSlot<T>> = slot.clone();
        let job: Job = Box::new(move || {
            let output: T = work();
            let waker: Option<Waker> = {
                let mut state = worker_slot.state.lock().expect("io slot lock poisoned");
                state.result = Some(output);
                state.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        let mut pending = self.queue.0.lock().expect("io pool lock poisoned");
        pending.push_back(job);
        drop(pending);
        self.queue.1.notify_one();
        IoFuture { slot }
    }
}

/// Tracks in-flight background operations on a [StdFile] so sync and drop wait cleanly.
#[derive(Debug, Default)]
struct InFlight {
    state: Mutex<InFlightState>,
    done: Condvar,
}

/// Active operations and write-barrier waiters for an [InFlight] tracker.
#[derive(Debug, Default)]
struct InFlightState {
    active_ops: usize,
    next_write: u64,
    active_writes: BTreeSet<u64>,
    sync_waiters: Vec<(u64, Waker)>,
}

/// Guard held by a background job until its syscall finishes.
struct OpGuard {
    in_flight: Arc<InFlight>,
    ticket: Option<u64>,
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        let (wakers, all_done): (Vec<Waker>, bool) = {
            let Ok(mut state) = self.in_flight.state.lock() else {
                return;
            };
            state.active_ops -= 1;
            let mut wakers: Vec<Waker> = Vec::default();
            if let Some(ticket) = self.ticket {
                state.active_writes.remove(&ticket);
                let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
                let mut i: usize = 0;
                while i < state.sync_waiters.len() {
                    if state.sync_waiters[i].0 <= oldest {
                        wakers.push(state.sync_waiters.swap_remove(i).1);
                    } else {
                        i += 1;
                    }
                }
            }
            (wakers, state.active_ops == 0)
        };
        if all_done {
            self.in_flight.done.notify_all();
        }
        for waker in wakers {
            waker.wake();
        }
    }
}

impl InFlight {
    /// Registers a non-mutating operation (read, metadata, or sync).
    fn start_op(self: &Arc<Self>) -> OpGuard {
        let mut state = self.state.lock().expect("in-flight lock poisoned");
        state.active_ops += 1;
        OpGuard {
            in_flight: self.clone(),
            ticket: None,
        }
    }

    /// Registers a mutating operation (write or truncate) with a monotonic ticket.
    fn start_write(self: &Arc<Self>) -> OpGuard {
        let mut state = self.state.lock().expect("in-flight lock poisoned");
        state.active_ops += 1;
        let ticket: u64 = state.next_write;
        state.next_write += 1;
        state.active_writes.insert(ticket);
        OpGuard {
            in_flight: self.clone(),
            ticket: Some(ticket),
        }
    }

    /// Captures a barrier after every write or truncate submitted so far.
    fn write_barrier(&self) -> u64 {
        self.state
            .lock()
            .expect("in-flight lock poisoned")
            .next_write
    }

    /// Waits asynchronously until every write or truncate before `barrier` has finished.
    fn wait_writes_before(&self, barrier: u64) -> impl Future<Output = ()> + Send + '_ {
        poll_fn(move |context| {
            let mut state = self.state.lock().expect("in-flight lock poisoned");
            let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
            if oldest >= barrier {
                return Poll::Ready(());
            }
            state.sync_waiters.push((barrier, context.waker().clone()));
            Poll::Pending
        })
    }

    /// Blocks until every in-flight operation on this file has dropped its file handle.
    fn wait_all(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        while state.active_ops > 0 {
            let Ok(guard) = self.done.wait(state) else {
                return;
            };
            state = guard;
        }
    }
}

/// A block file on the file system backed by a background I/O pool.
///
/// # Note
/// - Each async read, write, truncate, and sync runs on the background pool without blocking
///   executor threads.
/// - A sync waits for every write submitted before it, including dropped ones, before calling
///   the operating system sync.
/// - The file is locked for this [StdFile] alone, until it is dropped.
#[derive(Debug)]
pub(crate) struct StdFile {
    file: Arc<File>,
    in_flight: Arc<InFlight>,
}

impl Drop for StdFile {
    fn drop(&mut self) {
        self.in_flight.wait_all();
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
        IoPool::global().spawn(move || Self::create(&path)).await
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
        IoPool::global().spawn(move || Self::open(&path)).await
    }

    /// Creates the [StdFile] of an open `file`, and locks the file for it alone.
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
        let file: Arc<File> = self.file.clone();
        let guard: OpGuard = self.in_flight.start_op();
        IoPool::global()
            .spawn(move || {
                let _guard = guard;
                Ok(file.metadata()?.len() / BlockBuf::BLOCK_SIZE as u64)
            })
            .await
    }

    async fn read(&self, first: BlockId, mut buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let file: Arc<File> = self.file.clone();
        let guard: OpGuard = self.in_flight.start_op();
        IoPool::global()
            .spawn(move || {
                let _guard = guard;
                file.read_exact_at(buffer.as_bytes_mut(), first.offset())?;
                Ok(buffer)
            })
            .await
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let file: Arc<File> = self.file.clone();
        let guard: OpGuard = self.in_flight.start_write();
        IoPool::global()
            .spawn(move || {
                let _guard = guard;
                file.write_all_at(buffer.as_bytes(), first.offset())?;
                Ok(buffer)
            })
            .await
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        let file: Arc<File> = self.file.clone();
        let guard: OpGuard = self.in_flight.start_write();
        IoPool::global()
            .spawn(move || {
                let _guard = guard;
                file.set_len(end.offset())?;
                Ok(())
            })
            .await
    }

    async fn sync(&self) -> Result<(), Error> {
        let barrier: u64 = self.in_flight.write_barrier();
        self.in_flight.wait_writes_before(barrier).await;
        let file: Arc<File> = self.file.clone();
        let guard: OpGuard = self.in_flight.start_op();
        IoPool::global()
            .spawn(move || {
                let _guard = guard;
                #[cfg(target_os = "macos")]
                file.sync_all()?;
                #[cfg(not(target_os = "macos"))]
                file.sync_data()?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::TempPath;
    use crate::store::suite::block_on;
    use std::io::ErrorKind;
    use std::pin::pin;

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
    fn io_runs_on_background_worker_thread() {
        let caller: thread::ThreadId = thread::current().id();
        let worker: thread::ThreadId = block_on(IoPool::global().spawn(|| thread::current().id()));
        assert_ne!(worker, caller);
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
}
