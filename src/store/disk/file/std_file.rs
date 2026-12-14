use crate::Error;
use crate::disk::{BlockBuf, BlockFile, BlockId};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::FileExt;
use std::panic::{self, AssertUnwindSafe, catch_unwind};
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

/// Shared completion slot between an [IoPool] worker and its awaiting future.
struct IoSlot<T> {
    state: Mutex<IoSlotState<T>>,
}

/// State inside an [IoSlot].
struct IoSlotState<T> {
    result: Option<thread::Result<T>>,
    waker: Option<Waker>,
    cancelled: bool,
}

/// Future resolving to the result of a job submitted to [IoPool].
struct IoFuture<T> {
    slot: Arc<IoSlot<T>>,
    completed: bool,
}

impl<T> Future for IoFuture<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let mut state = self.slot.state.lock().expect("io slot lock poisoned");
        if let Some(result) = state.result.take() {
            drop(state);
            self.completed = true;
            return Poll::Ready(result.unwrap_or_else(|payload| panic::resume_unwind(payload)));
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for IoFuture<T> {
    fn drop(&mut self) {
        if !self.completed
            && let Ok(mut state) = self.slot.state.lock()
        {
            state.cancelled = true;
            state.waker = None;
        }
    }
}

/// Cancellation-safe future for [StdFile::create_async] that cleans up newly created files.
struct CreateFuture {
    path: PathBuf,
    slot: Arc<IoSlot<Result<StdFile, Error>>>,
    completed: bool,
}

impl Future for CreateFuture {
    type Output = Result<StdFile, Error>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.slot.state.lock().expect("io slot lock poisoned");
        if let Some(result) = state.result.take() {
            drop(state);
            self.completed = true;
            return Poll::Ready(result.unwrap_or_else(|payload| panic::resume_unwind(payload)));
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl Drop for CreateFuture {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let leftover: Option<thread::Result<Result<StdFile, Error>>> =
            if let Ok(mut state) = self.slot.state.lock() {
                state.cancelled = true;
                state.waker = None;
                state.result.take()
            } else {
                None
            };
        if let Some(Ok(Ok(file))) = leftover {
            drop(file);
            let _ = std::fs::remove_file(&self.path);
        }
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
        let mut spawned: usize = 0;
        for index in 0..workers {
            let queue: JobQueue = queue.clone();
            if thread::Builder::new()
                .name(format!("kvio-io-{index}"))
                .spawn(move || Self::worker(queue))
                .is_ok()
            {
                spawned += 1;
            }
        }
        assert!(spawned > 0, "failed to spawn any I/O worker thread");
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
            let _ = catch_unwind(AssertUnwindSafe(job));
        }
    }

    /// Enqueues `job` onto the background pool.
    fn push(&self, job: Job) {
        let mut pending = self.queue.0.lock().expect("io pool lock poisoned");
        pending.push_back(job);
        drop(pending);
        self.queue.1.notify_one();
    }

    /// Submits `work` to the pool and returns a future that resolves when it finishes.
    fn spawn<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> IoFuture<T> {
        let slot: Arc<IoSlot<T>> = Arc::new(IoSlot {
            state: Mutex::new(IoSlotState {
                result: None,
                waker: None,
                cancelled: false,
            }),
        });
        let worker_slot: Arc<IoSlot<T>> = slot.clone();
        self.push(Box::new(move || {
            let output: thread::Result<T> = catch_unwind(AssertUnwindSafe(work));
            let waker: Option<Waker> = {
                let mut state = worker_slot.state.lock().expect("io slot lock poisoned");
                state.result = Some(output);
                state.waker.take()
            };
            if let Some(waker) = waker {
                let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
            }
        }));
        IoFuture {
            slot,
            completed: false,
        }
    }

    /// Submits read-only `work` that is skipped if its future is cancelled before running.
    fn spawn_cancellable<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> IoFuture<Result<T, Error>> {
        let slot: Arc<IoSlot<Result<T, Error>>> = Arc::new(IoSlot {
            state: Mutex::new(IoSlotState {
                result: None,
                waker: None,
                cancelled: false,
            }),
        });
        let worker_slot: Arc<IoSlot<Result<T, Error>>> = slot.clone();
        self.push(Box::new(move || {
            let cancelled: bool = worker_slot
                .state
                .lock()
                .expect("io slot lock poisoned")
                .cancelled;
            if cancelled {
                return;
            }
            let output: thread::Result<Result<T, Error>> = catch_unwind(AssertUnwindSafe(work));
            let waker: Option<Waker> = {
                let mut state = worker_slot.state.lock().expect("io slot lock poisoned");
                if state.cancelled {
                    return;
                }
                state.result = Some(output);
                state.waker.take()
            };
            if let Some(waker) = waker {
                let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
            }
        }));
        IoFuture {
            slot,
            completed: false,
        }
    }

    /// Submits [StdFile::create] so cancelling before or after creation leaves no orphan file.
    fn spawn_create(&self, path: PathBuf) -> CreateFuture {
        let slot: Arc<IoSlot<Result<StdFile, Error>>> = Arc::new(IoSlot {
            state: Mutex::new(IoSlotState {
                result: None,
                waker: None,
                cancelled: false,
            }),
        });
        let worker_slot: Arc<IoSlot<Result<StdFile, Error>>> = slot.clone();
        let worker_path: PathBuf = path.clone();
        self.push(Box::new(move || {
            let cancelled: bool = worker_slot
                .state
                .lock()
                .expect("io slot lock poisoned")
                .cancelled;
            if cancelled {
                return;
            }
            let output: thread::Result<Result<StdFile, Error>> =
                catch_unwind(AssertUnwindSafe(|| StdFile::create(&worker_path)));
            let (waker, cleanup): (Option<Waker>, Option<StdFile>) = {
                let mut state = worker_slot.state.lock().expect("io slot lock poisoned");
                if state.cancelled {
                    let created: Option<StdFile> = match output {
                        Ok(Ok(file)) => Some(file),
                        _ => None,
                    };
                    (None, created)
                } else {
                    state.result = Some(output);
                    (state.waker.take(), None)
                }
            };
            if let Some(file) = cleanup {
                drop(file);
                let _ = std::fs::remove_file(&worker_path);
            }
            if let Some(waker) = waker {
                let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
            }
        }));
        CreateFuture {
            path,
            slot,
            completed: false,
        }
    }
}

/// Tracks in-flight background operations on a [StdFile] so sync and drop wait cleanly.
#[derive(Debug, Default)]
struct InFlight {
    state: Mutex<InFlightState>,
    done: Condvar,
}

/// Active operations and waiters for an [InFlight] tracker.
#[derive(Debug, Default)]
struct InFlightState {
    active_ops: usize,
    active_truncates: usize,
    next_write: u64,
    active_writes: BTreeSet<u64>,
    next_waiter: u64,
    sync_waiters: BTreeMap<u64, (u64, Waker)>,
    truncate_waiters: BTreeMap<u64, Waker>,
    drain_waiters: BTreeMap<u64, Waker>,
}

/// Guard held by a background job until its syscall and file handle drop finish.
struct OpGuard {
    in_flight: Arc<InFlight>,
    ticket: Option<u64>,
    is_truncate: bool,
}

/// Pairs an open file handle with its [OpGuard] so the handle always drops first.
struct FileOp {
    file: Arc<File>,
    _guard: OpGuard,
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
                let ready: Vec<u64> = state
                    .sync_waiters
                    .iter()
                    .filter_map(|(&id, &(barrier, _))| (barrier <= oldest).then_some(id))
                    .collect();
                for id in ready {
                    if let Some((_, waker)) = state.sync_waiters.remove(&id) {
                        wakers.push(waker);
                    }
                }
            }
            if self.is_truncate {
                state.active_truncates -= 1;
                if state.active_truncates == 0 {
                    wakers.extend(state.truncate_waiters.values().cloned());
                    state.truncate_waiters.clear();
                }
            }
            let all_done: bool = state.active_ops == 0;
            if all_done {
                wakers.extend(state.drain_waiters.values().cloned());
                state.drain_waiters.clear();
            }
            (wakers, all_done)
        };
        if all_done {
            self.in_flight.done.notify_all();
        }
        for waker in wakers {
            let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
        }
    }
}

/// Future that waits until every write before `barrier` finishes, removing itself on drop.
struct WaitWrites<'a> {
    in_flight: &'a InFlight,
    barrier: u64,
    waiter_id: Option<u64>,
}

impl Future for WaitWrites<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
        if oldest >= self.barrier {
            if let Some(id) = self.waiter_id.take() {
                state.sync_waiters.remove(&id);
            }
            return Poll::Ready(());
        }
        match self.waiter_id {
            Some(id) => {
                state
                    .sync_waiters
                    .insert(id, (self.barrier, context.waker().clone()));
            }
            None => {
                let id: u64 = state.next_waiter;
                state.next_waiter += 1;
                state
                    .sync_waiters
                    .insert(id, (self.barrier, context.waker().clone()));
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl Drop for WaitWrites<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take()
            && let Ok(mut state) = self.in_flight.state.lock()
        {
            state.sync_waiters.remove(&id);
        }
    }
}

/// Future that waits asynchronously until all in-flight operations finish.
struct DrainOps<'a> {
    in_flight: &'a InFlight,
    waiter_id: Option<u64>,
}

impl Future for DrainOps<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        if state.active_ops == 0 {
            if let Some(id) = self.waiter_id.take() {
                state.drain_waiters.remove(&id);
            }
            return Poll::Ready(());
        }
        match self.waiter_id {
            Some(id) => {
                state.drain_waiters.insert(id, context.waker().clone());
            }
            None => {
                let id: u64 = state.next_waiter;
                state.next_waiter += 1;
                state.drain_waiters.insert(id, context.waker().clone());
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl Drop for DrainOps<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take()
            && let Ok(mut state) = self.in_flight.state.lock()
        {
            state.drain_waiters.remove(&id);
        }
    }
}

/// Future that waits until no truncate is active, then registers a write atomically.
struct BeginWrite<'a> {
    in_flight: &'a Arc<InFlight>,
    waiter_id: Option<u64>,
}

impl Future for BeginWrite<'_> {
    type Output = OpGuard;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<OpGuard> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        if state.active_truncates == 0 {
            if let Some(id) = self.waiter_id.take() {
                state.truncate_waiters.remove(&id);
            }
            state.active_ops += 1;
            let ticket: u64 = state.next_write;
            state.next_write += 1;
            state.active_writes.insert(ticket);
            return Poll::Ready(OpGuard {
                in_flight: self.in_flight.clone(),
                ticket: Some(ticket),
                is_truncate: false,
            });
        }
        match self.waiter_id {
            Some(id) => {
                state.truncate_waiters.insert(id, context.waker().clone());
            }
            None => {
                let id: u64 = state.next_waiter;
                state.next_waiter += 1;
                state.truncate_waiters.insert(id, context.waker().clone());
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl Drop for BeginWrite<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take()
            && let Ok(mut state) = self.in_flight.state.lock()
        {
            state.truncate_waiters.remove(&id);
        }
    }
}

/// Future that waits for prior writes and active truncates, then registers a truncate atomically.
struct BeginTruncate<'a> {
    in_flight: &'a Arc<InFlight>,
    barrier: u64,
    sync_waiter_id: Option<u64>,
    truncate_waiter_id: Option<u64>,
}

impl Future for BeginTruncate<'_> {
    type Output = OpGuard;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<OpGuard> {
        let mut state = self
            .in_flight
            .state
            .lock()
            .expect("in-flight lock poisoned");
        let oldest: u64 = state.active_writes.first().copied().unwrap_or(u64::MAX);
        if oldest >= self.barrier && state.active_truncates == 0 {
            if let Some(id) = self.sync_waiter_id.take() {
                state.sync_waiters.remove(&id);
            }
            if let Some(id) = self.truncate_waiter_id.take() {
                state.truncate_waiters.remove(&id);
            }
            state.active_ops += 1;
            state.active_truncates += 1;
            let ticket: u64 = state.next_write;
            state.next_write += 1;
            state.active_writes.insert(ticket);
            return Poll::Ready(OpGuard {
                in_flight: self.in_flight.clone(),
                ticket: Some(ticket),
                is_truncate: true,
            });
        }
        if oldest < self.barrier {
            match self.sync_waiter_id {
                Some(id) => {
                    state
                        .sync_waiters
                        .insert(id, (self.barrier, context.waker().clone()));
                }
                None => {
                    let id: u64 = state.next_waiter;
                    state.next_waiter += 1;
                    state
                        .sync_waiters
                        .insert(id, (self.barrier, context.waker().clone()));
                    self.sync_waiter_id = Some(id);
                }
            }
        }
        if state.active_truncates > 0 {
            match self.truncate_waiter_id {
                Some(id) => {
                    state.truncate_waiters.insert(id, context.waker().clone());
                }
                None => {
                    let id: u64 = state.next_waiter;
                    state.next_waiter += 1;
                    state.truncate_waiters.insert(id, context.waker().clone());
                    self.truncate_waiter_id = Some(id);
                }
            }
        }
        Poll::Pending
    }
}

impl Drop for BeginTruncate<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.in_flight.state.lock() {
            if let Some(id) = self.sync_waiter_id.take() {
                state.sync_waiters.remove(&id);
            }
            if let Some(id) = self.truncate_waiter_id.take() {
                state.truncate_waiters.remove(&id);
            }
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
            is_truncate: false,
        }
    }

    /// Registers a mutating operation (write or truncate) with a monotonic ticket.
    #[cfg(test)]
    fn start_write(self: &Arc<Self>) -> OpGuard {
        let mut state = self.state.lock().expect("in-flight lock poisoned");
        state.active_ops += 1;
        let ticket: u64 = state.next_write;
        state.next_write += 1;
        state.active_writes.insert(ticket);
        OpGuard {
            in_flight: self.clone(),
            ticket: Some(ticket),
            is_truncate: false,
        }
    }

    /// Waits for any active truncate, then registers a write atomically.
    fn begin_write(self: &Arc<Self>) -> BeginWrite<'_> {
        BeginWrite {
            in_flight: self,
            waiter_id: None,
        }
    }

    /// Waits for prior writes and active truncates, then registers a truncate atomically.
    fn begin_truncate(self: &Arc<Self>) -> BeginTruncate<'_> {
        BeginTruncate {
            in_flight: self,
            barrier: self.write_barrier(),
            sync_waiter_id: None,
            truncate_waiter_id: None,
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
    fn wait_writes_before(&self, barrier: u64) -> WaitWrites<'_> {
        WaitWrites {
            in_flight: self,
            barrier,
            waiter_id: None,
        }
    }

    /// Waits asynchronously until every in-flight operation on this file has finished.
    fn drain(&self) -> DrainOps<'_> {
        DrainOps {
            in_flight: self,
            waiter_id: None,
        }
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
        IoPool::global().spawn_create(path).await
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
        IoPool::global()
            .spawn_cancellable(move || Self::open(&path))
            .await
    }

    /// Waits asynchronously until all in-flight operations on this file complete.
    pub(crate) async fn drain(&self) {
        self.in_flight.drain().await;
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
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.start_op(),
        };
        IoPool::global()
            .spawn_cancellable(move || Ok(op.file.metadata()?.len() / BlockBuf::BLOCK_SIZE as u64))
            .await
    }

    async fn read(&self, first: BlockId, mut buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.start_op(),
        };
        IoPool::global()
            .spawn_cancellable(move || {
                op.file
                    .read_exact_at(buffer.as_bytes_mut(), first.offset())?;
                Ok(buffer)
            })
            .await
    }

    async fn write(&self, first: BlockId, buffer: BlockBuf) -> Result<BlockBuf, Error> {
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.begin_write().await,
        };
        IoPool::global()
            .spawn(move || {
                op.file.write_all_at(buffer.as_bytes(), first.offset())?;
                Ok(buffer)
            })
            .await
    }

    async fn truncate(&self, end: BlockId) -> Result<(), Error> {
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.begin_truncate().await,
        };
        IoPool::global()
            .spawn(move || {
                op.file.set_len(end.offset())?;
                Ok(())
            })
            .await
    }

    async fn sync(&self) -> Result<(), Error> {
        let barrier: u64 = self.in_flight.write_barrier();
        self.in_flight.wait_writes_before(barrier).await;
        let op: FileOp = FileOp {
            file: self.file.clone(),
            _guard: self.in_flight.start_op(),
        };
        IoPool::global()
            .spawn(move || {
                #[cfg(target_os = "macos")]
                op.file.sync_all()?;
                #[cfg(not(target_os = "macos"))]
                op.file.sync_data()?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::TempPath;
    use crate::store::suite::{WakeFlag, block_on};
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
    fn io_pool_propagates_job_panic_and_keeps_working() {
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            block_on(IoPool::global().spawn(|| -> u64 { panic!("worker boom") }));
        }));
        assert!(panicked.is_err());
        assert_eq!(block_on(IoPool::global().spawn(|| 42u64)), 42);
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
    fn sync_waiters_are_deduplicated_and_removed_on_cancel() {
        let in_flight: Arc<InFlight> = Arc::default();
        let guard: OpGuard = in_flight.start_write();
        let barrier: u64 = in_flight.write_barrier();
        {
            let mut wait = pin!(in_flight.wait_writes_before(barrier));
            let flag: Arc<WakeFlag> = Arc::default();
            let waker: Waker = Waker::from(flag.clone());
            let mut context: Context = Context::from_waker(&waker);
            assert!(wait.as_mut().poll(&mut context).is_pending());
            assert!(wait.as_mut().poll(&mut context).is_pending());
            assert!(wait.as_mut().poll(&mut context).is_pending());
            assert_eq!(in_flight.state.lock().unwrap().sync_waiters.len(), 1);
        }
        assert_eq!(in_flight.state.lock().unwrap().sync_waiters.len(), 0);
        drop(guard);
    }

    #[test]
    fn cancelled_create_async_leaves_no_orphan_file() {
        let path: TempPath = TempPath::new("cancelled_create_async_leaves_no_orphan_file");
        // Drop before polling so the worker either skips creation or removes the file.
        for _ in 0..10 {
            let future: CreateFuture = IoPool::global().spawn_create(path.path().to_path_buf());
            let slot: Arc<IoSlot<Result<StdFile, Error>>> = future.slot.clone();
            drop(future);
            while Arc::strong_count(&slot) > 1 {
                thread::yield_now();
            }
            assert!(!path.path().exists());
        }
        // Drop after the worker finishes creation so CreateFuture::drop removes the file.
        let future: CreateFuture = IoPool::global().spawn_create(path.path().to_path_buf());
        let slot: Arc<IoSlot<Result<StdFile, Error>>> = future.slot.clone();
        while Arc::strong_count(&slot) > 2 {
            thread::yield_now();
        }
        assert!(path.path().exists());
        drop(future);
        assert!(!path.path().exists());
    }

    #[test]
    fn drain_wakes_when_in_flight_ops_finish() {
        let in_flight: Arc<InFlight> = Arc::default();
        let guard: OpGuard = in_flight.start_op();
        let flag: Arc<WakeFlag> = Arc::default();
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut drain = pin!(in_flight.drain());
        assert!(drain.as_mut().poll(&mut context).is_pending());
        assert!(!flag.is_woken());
        drop(guard);
        assert!(flag.is_woken());
        assert_eq!(drain.as_mut().poll(&mut context), Poll::Ready(()));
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

    #[test]
    fn truncate_and_write_serialize_through_in_flight() {
        let in_flight: Arc<InFlight> = Arc::default();
        let write_guard: OpGuard = in_flight.start_write();
        let flag: Arc<WakeFlag> = Arc::default();
        let waker: Waker = Waker::from(flag.clone());
        let mut context: Context = Context::from_waker(&waker);
        let mut truncate = pin!(in_flight.begin_truncate());
        assert!(truncate.as_mut().poll(&mut context).is_pending());
        drop(write_guard);
        assert!(flag.is_woken());
        let Poll::Ready(truncate_guard) = truncate.as_mut().poll(&mut context) else {
            panic!("truncate must start once prior write completes");
        };
        let write_flag: Arc<WakeFlag> = Arc::default();
        let write_waker: Waker = Waker::from(write_flag.clone());
        let mut write_context: Context = Context::from_waker(&write_waker);
        let mut next_write = pin!(in_flight.begin_write());
        assert!(next_write.as_mut().poll(&mut write_context).is_pending());
        drop(truncate_guard);
        assert!(write_flag.is_woken());
        assert!(matches!(
            next_write.as_mut().poll(&mut write_context),
            Poll::Ready(_)
        ));
    }
}
