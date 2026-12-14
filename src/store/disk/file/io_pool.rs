use crate::Error;
use crate::disk::{BlockBuf, BlockId, FileOp, StdFile};
use std::collections::VecDeque;
use std::os::unix::fs::FileExt;
use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Waker};
use std::thread;

/// A process-wide pool of threads that run the blocking calls of each [StdFile].
///
/// # Note
/// - A job is a typed [IoJob], so a push allocates nothing for it.
/// - Each worker has a queue of its own, so pushes and takes spread over the locks.
/// - A push goes to a waiting worker if there is one, and to the next worker in turn if not.
/// - A worker takes from the other queues once its own is empty, so no job waits on a slow one.
/// - A push signals a worker only if one is waiting, so a busy pool makes no signal calls.
pub(crate) struct IoPool {
    workers: Vec<IoWorker>,

    /// The workers that wait for a job, a bit each.
    idle: AtomicU64,

    /// The count of the pushes made while no worker was waiting.
    turns: AtomicUsize,
}

/// A worker of an [IoPool].
#[derive(Default)]
struct IoWorker {
    queue: Mutex<IoQueue>,
    ready: Condvar,
}

/// The queue of an [IoWorker].
#[derive(Default)]
struct IoQueue {
    jobs: VecDeque<IoJob>,

    /// Whether the worker is to look for jobs again, which a push may have left with another.
    woken: bool,
}

/// A job of an [IoPool].
pub(crate) enum IoJob {
    /// Reads the blocks from the `first` on into the `buffer`. It's skipped once cancelled.
    Read {
        op: FileOp,
        first: BlockId,
        buffer: BlockBuf,
        slot: Arc<IoSlot<Result<BlockBuf, Error>>>,
    },

    /// Writes the `buffer` to the blocks from the `first` on.
    Write {
        op: FileOp,
        first: BlockId,
        buffer: BlockBuf,
        slot: Arc<IoSlot<Result<BlockBuf, Error>>>,
    },

    /// Cuts the file off before the `end` block.
    Truncate {
        op: FileOp,
        end: BlockId,
        slot: Arc<IoSlot<Result<(), Error>>>,
    },

    /// Makes the file's data durable.
    Sync {
        op: FileOp,
        slot: Arc<IoSlot<Result<(), Error>>>,
    },

    /// Gets the number of whole blocks in the file. It's skipped once cancelled.
    Blocks {
        op: FileOp,
        slot: Arc<IoSlot<Result<u64, Error>>>,
    },

    /// Opens the file at the `path`. It's skipped once cancelled.
    Open {
        path: PathBuf,
        slot: Arc<IoSlot<Result<StdFile, Error>>>,
    },

    /// Creates the file at the `path`, and removes it if the creation was cancelled.
    Create {
        path: PathBuf,
        slot: Arc<IoSlot<Result<StdFile, Error>>>,
    },

    /// Runs a function of a test.
    #[cfg(test)]
    Call(Box<dyn FnOnce() + Send>),
}

/// The result of a job of an [IoPool], shared with its [IoFuture].
pub(crate) struct IoSlot<T> {
    state: Mutex<IoSlotState<T>>,
}

/// The state of an [IoSlot].
struct IoSlotState<T> {
    result: Option<thread::Result<T>>,
    waker: Option<Waker>,
    cancelled: bool,
}

/// A future of the result of a job of an [IoPool].
pub(crate) struct IoFuture<T> {
    slot: Arc<IoSlot<T>>,
    completed: bool,
}

/// A future of [StdFile::create_async] that removes the file it creates if it's dropped first.
pub(crate) struct CreateFuture {
    path: PathBuf,
    slot: Arc<IoSlot<Result<StdFile, Error>>>,
    completed: bool,
}

impl IoPool {
    //! Constants

    /// The fewest worker threads.
    const MIN_WORKERS: usize = 4;

    /// The most worker threads.
    const MAX_WORKERS: usize = 8;
}

impl IoPool {
    //! Construction

    /// Gets the process-wide pool, and starts its worker threads at the first use.
    pub(crate) fn global() -> &'static Self {
        static POOL: OnceLock<&'static IoPool> = OnceLock::new();
        POOL.get_or_init(Self::start)
    }

    /// Starts a pool with a worker thread for each core, within the bounds.
    ///
    /// # Panics
    /// - If no worker thread can be started.
    fn start() -> &'static Self {
        let count: usize = thread::available_parallelism().map_or(Self::MIN_WORKERS, |count| {
            count.get().clamp(Self::MIN_WORKERS, Self::MAX_WORKERS)
        });
        let pool: &'static Self = Box::leak(Box::new(Self {
            workers: (0..count).map(|_| IoWorker::default()).collect(),
            idle: AtomicU64::default(),
            turns: AtomicUsize::default(),
        }));
        for index in 0..count {
            let spawned = thread::Builder::new()
                .name(format!("kvio-io-{index}"))
                .spawn(move || pool.work(index));
            assert!(spawned.is_ok(), "failed to spawn an I/O worker thread");
        }
        pool
    }
}

impl IoPool {
    //! Jobs

    /// Queues the `job`.
    ///
    /// # Note
    /// - It claims a waiting worker for the job, so pushes at one time go to different workers.
    /// - It goes to the next worker in turn if none waits. Then a worker that waits by now takes it.
    pub(crate) fn push(&self, job: IoJob) {
        let claimed: Option<usize> = self.claim_idle();
        let index: usize = claimed
            .unwrap_or_else(|| self.turns.fetch_add(1, Ordering::Relaxed) % self.workers.len());
        self.workers[index].queue().jobs.push_back(job);
        if let Some(index) = claimed.or_else(|| self.claim_idle()) {
            self.workers[index].wake();
        }
    }

    /// Takes the idle mark of a waiting worker, and gets its index, if one waits.
    fn claim_idle(&self) -> Option<usize> {
        let mut idle: u64 = self.idle.load(Ordering::SeqCst);
        while idle != 0 {
            let claimed: u64 = idle & (idle - 1);
            match self
                .idle
                .compare_exchange_weak(idle, claimed, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(idle.trailing_zeros() as usize),
                Err(now) => idle = now,
            }
        }
        None
    }

    /// Runs the jobs of the worker at the `index` until the process exits.
    ///
    /// # Note
    /// - Before it waits, it marks itself idle and then looks at each queue again.
    /// - A push claims an idle mark after it queues its job, so one of the two sees the other.
    fn work(&self, index: usize) {
        let bit: u64 = 1 << index;
        loop {
            if let Some(job) = self.take(index) {
                let _ = catch_unwind(AssertUnwindSafe(|| job.run()));
                continue;
            }
            self.idle.fetch_or(bit, Ordering::SeqCst);
            if let Some(job) = self.take(index) {
                self.idle.fetch_and(!bit, Ordering::SeqCst);
                let _ = catch_unwind(AssertUnwindSafe(|| job.run()));
                continue;
            }
            self.workers[index].wait();
            self.idle.fetch_and(!bit, Ordering::SeqCst);
        }
    }

    /// Takes the next job of the worker at the `index`, or of another one if it has none.
    fn take(&self, index: usize) -> Option<IoJob> {
        let count: usize = self.workers.len();
        (0..count).find_map(|offset| {
            let worker: &IoWorker = &self.workers[(index + offset) % count];
            worker.queue().jobs.pop_front()
        })
    }

    /// Runs the `call` on a worker thread and gets its output, or the panic it made.
    #[cfg(test)]
    pub(crate) fn spawn<T: Send + 'static>(
        &self,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> IoFuture<T> {
        let slot: Arc<IoSlot<T>> = IoSlot::new();
        let worker_slot: Arc<IoSlot<T>> = slot.clone();
        self.push(IoJob::Call(Box::new(move || {
            worker_slot.finish(catch_unwind(AssertUnwindSafe(call)));
        })));
        IoFuture::new(slot)
    }
}

impl IoWorker {
    //! Waits

    /// Locks the queue.
    fn queue(&self) -> MutexGuard<'_, IoQueue> {
        self.queue.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Waits until the queue has a job, or the worker is woken.
    fn wait(&self) {
        let mut queue: MutexGuard<'_, IoQueue> = self.queue();
        while queue.jobs.is_empty() && !queue.woken {
            queue = self.ready.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
        queue.woken = false;
    }

    /// Wakes the worker, so it looks for jobs again.
    fn wake(&self) {
        self.queue().woken = true;
        self.ready.notify_one();
    }
}

impl IoJob {
    //! Running

    /// Runs the job, and wakes its future.
    ///
    /// # Note
    /// - The file handle and its guard drop before the future is woken.
    fn run(self) {
        match self {
            Self::Read {
                op,
                first,
                mut buffer,
                slot,
            } => slot.finish_unless_cancelled(|| {
                op.file
                    .read_exact_at(buffer.as_bytes_mut(), first.offset())?;
                drop(op);
                Ok(buffer)
            }),
            Self::Write {
                op,
                first,
                buffer,
                slot,
            } => slot.finish_with(|| {
                op.file.write_all_at(buffer.as_bytes(), first.offset())?;
                drop(op);
                Ok(buffer)
            }),
            Self::Truncate { op, end, slot } => slot.finish_with(|| {
                op.file.set_len(end.offset())?;
                drop(op);
                Ok(())
            }),
            Self::Sync { op, slot } => slot.finish_with(|| {
                StdFile::sync_data(&op.file)?;
                drop(op);
                Ok(())
            }),
            Self::Blocks { op, slot } => slot.finish_unless_cancelled(|| {
                let len: u64 = op.file.metadata()?.len();
                drop(op);
                Ok(len / BlockBuf::BLOCK_SIZE as u64)
            }),
            Self::Open { path, slot } => slot.finish_unless_cancelled(|| StdFile::open(&path)),
            Self::Create { path, slot } => Self::create(path, slot),
            #[cfg(test)]
            Self::Call(call) => call(),
        }
    }

    /// Creates the file at the `path` for the `slot`, unless it's cancelled.
    ///
    /// # Note
    /// - If it's cancelled while the file is created, the file is removed.
    fn create(path: PathBuf, slot: Arc<IoSlot<Result<StdFile, Error>>>) {
        if slot.is_cancelled() {
            return;
        }
        let output: thread::Result<Result<StdFile, Error>> =
            catch_unwind(AssertUnwindSafe(|| StdFile::create(&path)));
        if let Err(Ok(Ok(file))) = slot.try_finish(output) {
            drop(file);
            let _ = std::fs::remove_file(&path);
        }
    }
}

impl<T> IoSlot<T> {
    //! Construction

    /// Creates an empty slot.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(IoSlotState {
                result: None,
                waker: None,
                cancelled: false,
            }),
        })
    }
}

impl<T> IoSlot<T> {
    //! Results

    /// Locks the state.
    fn state(&self) -> MutexGuard<'_, IoSlotState<T>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Checks whether the slot's future was dropped before it got the result.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.state().cancelled
    }

    /// Sets the `output` and wakes the future.
    pub(crate) fn finish(&self, output: thread::Result<T>) {
        let _ = self.try_finish(output);
    }

    /// Sets the `output` and wakes the future, or gives it back if the future was dropped.
    fn try_finish(&self, output: thread::Result<T>) -> Result<(), thread::Result<T>> {
        let waker: Option<Waker> = {
            let mut state: MutexGuard<'_, IoSlotState<T>> = self.state();
            if state.cancelled {
                return Err(output);
            }
            state.result = Some(output);
            state.waker.take()
        };
        if let Some(waker) = waker {
            let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
        }
        Ok(())
    }

    /// Runs the `call`, then sets its output and wakes the future.
    pub(crate) fn finish_with(&self, call: impl FnOnce() -> T) {
        self.finish(catch_unwind(AssertUnwindSafe(call)));
    }

    /// Runs the `call` as [IoSlot::finish_with] does, unless the future was dropped.
    fn finish_unless_cancelled(&self, call: impl FnOnce() -> T) {
        if !self.is_cancelled() {
            self.finish_with(call);
        }
    }

    /// Takes the result, or keeps the `waker` to wake once there is one.
    fn poll_result(&self, waker: &Waker) -> Poll<T> {
        let mut state: MutexGuard<'_, IoSlotState<T>> = self.state();
        match state.result.take() {
            Some(result) => {
                drop(state);
                Poll::Ready(result.unwrap_or_else(|payload| panic::resume_unwind(payload)))
            }
            None => {
                state.waker = Some(waker.clone());
                Poll::Pending
            }
        }
    }

    /// Marks the slot as cancelled, and takes its result if there is one.
    fn cancel(&self) -> Option<thread::Result<T>> {
        let mut state: MutexGuard<'_, IoSlotState<T>> = self.state();
        state.cancelled = true;
        state.waker = None;
        state.result.take()
    }
}

impl<T> IoFuture<T> {
    //! Construction

    /// Creates the future of the result in the `slot`.
    pub(crate) fn new(slot: Arc<IoSlot<T>>) -> Self {
        Self {
            slot,
            completed: false,
        }
    }
}

impl<T> Future for IoFuture<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let polled: Poll<T> = self.slot.poll_result(context.waker());
        self.completed = polled.is_ready();
        polled
    }
}

impl<T> Drop for IoFuture<T> {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.slot.cancel();
        }
    }
}

impl CreateFuture {
    //! Construction

    /// Creates the file at the `path` on the `pool`.
    pub(crate) fn new(pool: &IoPool, path: PathBuf) -> Self {
        let slot: Arc<IoSlot<Result<StdFile, Error>>> = IoSlot::new();
        pool.push(IoJob::Create {
            path: path.clone(),
            slot: slot.clone(),
        });
        Self {
            path,
            slot,
            completed: false,
        }
    }
}

impl Future for CreateFuture {
    type Output = Result<StdFile, Error>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let polled: Poll<Self::Output> = self.slot.poll_result(context.waker());
        self.completed = polled.is_ready();
        polled
    }
}

impl Drop for CreateFuture {
    fn drop(&mut self) {
        if !self.completed
            && let Some(Ok(Ok(file))) = self.slot.cancel()
        {
            drop(file);
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::TempPath;
    use crate::store::suite::block_on;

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
    fn many_jobs_from_many_threads_all_finish() {
        let threads: Vec<thread::JoinHandle<u64>> = (0..8u64)
            .map(|index| {
                thread::spawn(move || {
                    (0..500u64)
                        .map(|job| block_on(IoPool::global().spawn(move || index * job)))
                        .sum()
                })
            })
            .collect();
        for (index, thread) in threads.into_iter().enumerate() {
            let expected: u64 = index as u64 * (0..500u64).sum::<u64>();
            assert_eq!(thread.join().unwrap(), expected, "thread: {index}");
        }
    }

    #[test]
    fn cancelled_create_async_leaves_no_orphan_file() {
        let path: TempPath = TempPath::new("cancelled_create_async_leaves_no_orphan_file");
        // Drop before polling so the worker either skips creation or removes the file.
        for _ in 0..10 {
            let future: CreateFuture = CreateFuture::new(IoPool::global(), path.path().into());
            let slot: Arc<IoSlot<Result<StdFile, Error>>> = future.slot.clone();
            drop(future);
            while Arc::strong_count(&slot) > 1 {
                thread::yield_now();
            }
            assert!(!path.path().exists());
        }
        // Drop after the worker finishes creation so CreateFuture::drop removes the file.
        let future: CreateFuture = CreateFuture::new(IoPool::global(), path.path().into());
        let slot: Arc<IoSlot<Result<StdFile, Error>>> = future.slot.clone();
        while Arc::strong_count(&slot) > 2 {
            thread::yield_now();
        }
        assert!(path.path().exists());
        drop(future);
        assert!(!path.path().exists());
    }
}
